//! From a run of the guest's instructions to arm64 code that does the same (ADR 0014,
//! points 1, 3, 5 and 6).
//!
//! The integer instructions the primitives are mostly made of: moves, arithmetic and
//! logic on operands of 8, 16, 32 and 64 bits, shifts and rotations and bit scans on 32
//! and 64, the stack, and jumps. An instruction that is not in the list, or has a
//! prefix that is not read here, is not translated: the block ends before it and the
//! interpreter runs it.
//!
//! What generated code may rely on, and must keep:
//! - x0 to x15 are the guest's registers at every instruction's start, and at every
//!   load or store inside one: a fault there leaves the block with them as they are.
//!   So an instruction changes no guest register before its last load or store.
//! - the record of the flags (x21 to x23) is what the last instruction that set them
//!   left: written when that instruction is done, not before.
//! - x16, x17, x25, x26, x29 and x30 are scratch within one instruction (the way in
//!   keeps the host's own x29 and x30; generated code calls nothing).
//! - x27 counts the instructions of blocks run to their ends: each way out of a block
//!   adds the block's to it, so that a block may go on to the next without Rust
//!   between (R009).

use super::a64::{self, Aes, Atomic, Cond, Fcm, Fp, FpSize, Lane, Logic, Mem as Op, Shift, Size, V3, VLogic, VShift, Whole};
use super::{BASE, CPU, HOST, KEPT_D8, LEFT_AT_END, LEFT_FOR_THE_INTERPRETER, RAN, REASON, TABLE, TABLE_BITS, XMM_LOADED};
use crate::cpu::{Cpu, REC_ADC, REC_ADD, REC_ADD_BY_RESULT, REC_BLSI, REC_BLSMSK, REC_BLSR, REC_BSF, REC_BSR, REC_BZHI, REC_CARRY_GIVEN, REC_FLOAT, REC_IMUL, REC_KEEP, REC_LOGIC, REC_MUL, REC_SBB, REC_SHIFT, REC_SIGN_ZERO, REC_SUB, REC_SUB_BY_RESULT, REC_LZCNT, REC_TZCNT, REC_ZERO};
use crate::mem::{Mem, PAGE};
use std::mem::offset_of;

/// The most instructions in one block.
const MOST: usize = 64;
/// A REP MOVS or REP STOS of this many elements or more is the interpreter's (a
/// power of two).
const MOST_REPEATS: u64 = 64;

// Scratch, and the record of the flags.
const T0: u8 = 16;
const T1: u8 = 17;
const T2: u8 = 25;
const T3: u8 = 26;
const T4: u8 = 29;
const T5: u8 = 30;
const RCX: u8 = 1;
const RDX: u8 = 2;
const REC_KIND: u8 = 21;
const REC_A: u8 = 22;
const REC_B: u8 = 23;
const RSP: u8 = 4;
// Scratch among the vector registers (ADR 0015).
const V0: u8 = 16;
const V1: u8 = 17;
const V2: u8 = 18;
// One more, for an instruction of 256 bits that makes both halves before it writes
// either (R256). (Not `V3`: that is the host's instructions of three registers.)
const VX: u8 = 19;
/// The first of the host's registers that a block keeps upper halves in (R264),
/// and how many there are: v20 to v31.
const KEPT: u8 = 20;
const KEPT_MANY: u8 = 12;
/// What may be kept in them, by its place in `Emit::kept`: the sixteen upper halves,
/// and what a table is looked up by (R299).
const KEPT_FOR: usize = 20;
const BYTES_LOW: usize = 16;
const BYTES_HIGH: usize = 17;
/// The numbers 0 to 3 in the bytes of each element, which those are made with (R300).
const BYTES_FROM: usize = 18;
/// A register to work in, for an instruction that has the four others full (R303).
const SPARE: usize = 19;

/// Whether the host has Arm's AES instructions and its polynomial multiplication
/// (one feature to Rust): asked once. Without them AES's four and PCLMULQDQ stay
/// the interpreter's (R125).
fn host_aes() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(|| std::arch::is_aarch64_feature_detected!("aes"))
}

/// The opcodes behind 0F 38h (200h added) and 0F 3Ah (300h) that are translated, in
/// their legacy forms and behind VEX (R123, R125): PSHUFB, PALIGNR, AESENC,
/// AESENCLAST, AESDEC, AESDECLAST, PCLMULQDQ.
fn is_three(op: u16) -> bool {
    // (And PABSB, PABSW, PABSD, and those of `one_of_the_hosts`: R129.)
    // (And ROUNDPS, ROUNDPD, ROUNDSS and ROUNDSD, and PACKUSDW: R272.)
    // (And the extractions of an element, PEXTRB, PEXTRW, PEXTRD and PEXTRQ, and
    // EXTRACTPS: R287.)
    matches!(op, 0x200 | 0x30f | 0x322 | 0x21c..=0x21e | 0x30c | 0x30d | 0x308..=0x30b | 0x22b | 0x314..=0x317) || op >= 0x200 && one_of_the_hosts(op).is_some() || matches!(op, 0x2dc..=0x2df | 0x344) && host_aes()
}

/// A block as translated: its code, and for the instruction at each place in it where
/// its code begins (in instructions of the host's) and its address in the guest.
pub struct Built {
    pub words: Vec<u32>,
    pub starts: Vec<(u32, u64)>,
    /// The first address after the block's last instruction.
    pub end: u64,
    /// What of the guest's code the block rests on besides its own instructions: the
    /// lowest and one past the highest address that was read to decide that a record
    /// of the flags need not be written (R013). A store there forgets the block as a
    /// store to its own instructions does.
    pub seen: Option<(u64, u64)>,
    /// Each instruction read past the block's own to say that flags are dead, as
    /// the guest's addresses from and to (R084): within `seen`, but only what was
    /// read, for a cache of translations to compare (ADR 0021, point 2).
    pub read: Vec<(u64, u64)>,
    /// The landings of returns (R046): for each CALL in the block, its `bl` (counted
    /// from the block's start) and the guest's return address, which the host
    /// instruction after the `bl` is a way out to. Where another block has the same
    /// CALL already, whoever keeps the blocks makes this `bl` a jump to that one: a
    /// return address has one landing, or the host would foresee the wrong one.
    pub pads: Vec<(u32, u64)>,
    /// Where each lookup in the table of blocks has the instruction that says the
    /// table's size (`lookup_word`), counted from the block's start: written with
    /// `TABLE_BITS`, and again by whoever keeps the table when it grows (R074).
    pub lookups: Vec<u32>,
    /// With `--jit-count`: the counter at the block's beginning, and for each way out
    /// before its last instruction its counter and how many of the block's
    /// instructions had run (R076); and for each instruction how many of its words
    /// never run in an ordinary going (R217): those written for the counting
    /// alone, and a lookup's way out for an address the table does not hold.
    pub counted: Option<(u32, Vec<(u32, u32)>, Vec<u32>)>,
    /// Where the code of the block's own instructions ends: what comes after is
    /// ways out that are run only when taken.
    pub body: u32,
    /// Where what leaves for r64m begins (R228): the ways out to the interpreter
    /// and what the unjoined ways out go to. Whoever keeps the block may write it
    /// away from the rest; the only things that reach into it are `b` and `bl`
    /// from before it, and nothing in it reaches back by a distance.
    pub far: u32,
    /// The runs of packed operations that are looked at once (R301).
    pub runs: Vec<Run>,
}

/// A run (R301): a stretch of a block's instructions that write the guest's
/// registers without being looked at, with one look after the last. What they
/// write was put aside before the first (`Cpu::aside`); whoever finds the block
/// left from inside the stretch, by the look or by a fault, puts it back and has
/// the interpreter begin at the first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Run {
    /// Which of the block's instructions is the first, and how many there are.
    pub first: u16,
    pub many: u16,
    /// The registers put aside, bit i for register i: general ones, and the lower
    /// halves of vector registers. (The upper halves need not be: a run writes none
    /// to the CPU's record before it has been looked at.)
    pub general: u16,
    pub low: u16,
    /// The record of the flags is aside too.
    pub record: bool,
}

/// What an address was made of (R146): a register and a displacement, or a constant.
#[derive(Clone, Copy)]
enum Made {
    Reg(u8, i64),
    Const(u64),
}

/// Where an operand in memory is (R214): at an address in the guest that a register
/// holds, or at RSP and a constant, reached from RSP's own register.
#[derive(Clone, Copy)]
enum At {
    Guest(u8),
    Slot(i64),
}

/// How RSP is named by an instruction as a register (R214), not as the base of an
/// address: not at all; in a way that is translated with RSP's register as it is;
/// by registers alone, done between taking the base off and putting it on; or in a
/// way that is the interpreter's.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stack {
    No,
    Native,
    Between,
    Refuse,
}

/// Whether RSP is the register an instruction's `reg` names, and its operand.
/// (Without REX the fourth register of 8 bits is AH. A vector instruction's are XMM
/// registers but for the few that take or give a general one.)
fn names_rsp(ins: &Ins) -> (bool, bool) {
    let op = ins.op;
    let vector = is_sse(op) || ins.vex || op >= 0x200;
    let reg = ins.reg == RSP
        && if vector {
            matches!(op, 0x12c | 0x1d7 | 0x150)
        } else {
            (ins.rex || ins.size != 8)
                && matches!(
                    op,
                    0x01..=0x3b | 0x50..=0x5f | 0x63 | 0x69 | 0x6b | 0x85 | 0x87 | 0x89 | 0x8b | 0x8d | 0x91..=0x97 | 0xb8..=0xbf
                        | 0x140..=0x14f | 0x1a3 | 0x1a4 | 0x1ab | 0x1ac | 0x1af | 0x1b1 | 0x1b3 | 0x1b6 | 0x1b7 | 0x1bb..=0x1bf | 0x1c8..=0x1cf
                )
        };
    let rm = matches!(ins.rm, Rm::Reg(RSP))
        && if vector {
            matches!(op, 0x12a | 0x16e | 0x322) || op == 0x17e && ins.pre == 1
        } else {
            ins.rex || !(ins.size == 8 || matches!(op, 0x1b6 | 0x1be))
        };
    (reg, rm)
}

fn stack_use(ins: &Ins) -> Stack {
    let (reg, rm) = names_rsp(ins);
    if !reg && !rm {
        return Stack::No;
    }
    let (op, field, wide) = (ins.op, ins.reg & 7, ins.size == 64);
    let native = match op {
        // PUSH RSP.
        0x50..=0x57 => true,
        // MOV to and from RSP, LEA into it, ADD and SUB of it and a constant, at 64
        // bits; CMP with it.
        0x89 | 0x8b => wide && !(reg && rm),
        0x8d => wide,
        0x81 | 0x83 => wide && matches!(field, 0 | 5),
        0x39 | 0x3b => ins.size >= 32 && !(reg && rm),
        _ => false,
    };
    if native {
        return Stack::Native;
    }
    // What can leave by no way out: no operand in memory, no carry to be found, no
    // division.
    let between = matches!(ins.rm, Rm::Reg(_))
        && ins.size >= 32
        && match op {
            0x01 | 0x03 | 0x09 | 0x0b | 0x21 | 0x23 | 0x29 | 0x2b | 0x31 | 0x33 | 0x39 | 0x3b | 0x85 | 0x89 | 0x8b | 0xb8..=0xbf | 0xc7 => true,
            // XCHG of two registers: three moves.
            0x87 | 0x91..=0x97 => true,
            // CMOVcc from RSP (R260: `cmove r12, rsp` is in OpenSSL's SHA). Into RSP
            // it stays the interpreter's.
            0x140..=0x14f => !reg,
            0x81 | 0x83 => !matches!(field, 2 | 3),
            0xf7 => field == 0,
            _ => false,
        };
    if between { Stack::Between } else { Stack::Refuse }
}

fn fp_scale(size: FpSize) -> u32 {
    match size {
        FpSize::S => 2,
        FpSize::D => 3,
        FpSize::Q => 4,
    }
}

/// The address a check's way out loads from (R149), with the instruction's number in
/// the block in its low bits: bits 52 to 55 are set, so no host has it.
pub const CHECKED: u64 = 0x00f0 << 48;

/// How far from a checked register an address may be and not be checked (R146).
const NEAR: u64 = 1 << 20;
const _: () = assert!(2 * NEAR + 64 <= crate::mem::GUARD);

/// The general registers a host instruction may write, as a mask: more than it
/// does rather than fewer (R146). Rd or Rt; for loads and stores also a second
/// register a pair loads, the status or old value an exclusive store or a
/// compare-and-swap writes, and the base register where the address is written
/// back to it.
pub fn may_write(w: u32) -> u32 {
    let bit = |r: u32| 1u32 << (r & 31);
    let (rt, rn, rt2, rs) = (bit(w), bit(w >> 5), bit(w >> 10), bit(w >> 16));
    if w >> 25 & 0b101 != 0b100 {
        return rt;
    }
    match w >> 27 & 7 {
        // Exclusive and ordered loads and stores, compare-and-swap.
        0b001 => rt | rt2 | rs,
        // Pairs: written back where bit 23 is set (before or after).
        0b101 => rt | rt2 | if w >> 23 & 1 != 0 { rn } else { 0 },
        0b111 => {
            if w >> 24 & 1 != 0 {
                rt
            } else if w >> 21 & 1 != 0 {
                // A register's offset, or an atomic operation (which has Rs).
                rt | if w >> 10 & 3 == 0 { rs } else { 0 }
            } else if w >> 10 & 1 != 0 {
                // Written back, before or after.
                rt | rn
            } else {
                rt
            }
        }
        _ => rt | rt2 | rs | rn,
    }
}

/// The guest's vector registers (the host's v0 to v15) a host instruction may
/// write, as a mask: more than it does rather than fewer (R297).
pub fn may_write_vector(w: u32) -> u16 {
    let bit = |r: u32| (1u32 << (r & 31)) as u16;
    if w >> 25 & 7 == 7 {
        // What works on vectors and floats, but for FCMP and FCCMP, which have
        // the flags to write and something else where Rd is.
        return if w & 0xff20_fc07 == 0x1e20_2000 || w & 0xff20_0c00 == 0x1e20_0400 { 0 } else { bit(w) };
    }
    if w >> 25 & 5 != 4 || w >> 26 & 1 == 0 {
        return 0;
    }
    let load = w >> 22 & 1 != 0;
    match w >> 27 & 7 {
        // A constant beside the code: always a load.
        0b011 if w >> 24 & 1 == 0 => bit(w),
        _ if !load => 0,
        0b101 => bit(w) | bit(w >> 10),
        0b111 | 0b011 => bit(w),
        // Of one to four registers in a row.
        _ => (0..4).map(|i| bit(w + i)).fold(0, |a, b| a | b),
    }
}

/// The host's instructions that put elements of 32 bits of two registers in another
/// order: which elements they give, 0 to 3 the first register's and 4 to 7 the
/// second's.
type Order = ([u8; 4], fn(u8, u8, u8) -> u32);
const ORDERS: [Order; 16] = [
    ([0, 4, 1, 5], |d, a, b| a64::vec3(V3::Zip1, Lane::S, d, a, b)),
    ([2, 6, 3, 7], |d, a, b| a64::vec3(V3::Zip2, Lane::S, d, a, b)),
    ([0, 2, 4, 6], |d, a, b| a64::vec3(V3::Uzp1, Lane::S, d, a, b)),
    ([1, 3, 5, 7], |d, a, b| a64::vec3(V3::Uzp2, Lane::S, d, a, b)),
    ([0, 4, 2, 6], |d, a, b| a64::vec3(V3::Trn1, Lane::S, d, a, b)),
    ([1, 5, 3, 7], |d, a, b| a64::vec3(V3::Trn2, Lane::S, d, a, b)),
    ([0, 1, 4, 5], |d, a, b| a64::vec3(V3::Zip1, Lane::D, d, a, b)),
    ([2, 3, 6, 7], |d, a, b| a64::vec3(V3::Zip2, Lane::D, d, a, b)),
    ([1, 2, 3, 4], |d, a, b| a64::ext(d, a, b, 4)),
    ([2, 3, 4, 5], |d, a, b| a64::ext(d, a, b, 8)),
    ([3, 4, 5, 6], |d, a, b| a64::ext(d, a, b, 12)),
    ([1, 0, 3, 2], |d, a, _| a64::rev64_s(d, a)),
    ([0, 0, 0, 0], |d, a, _| a64::dup_s(d, a, 0)),
    ([1, 1, 1, 1], |d, a, _| a64::dup_s(d, a, 1)),
    ([2, 2, 2, 2], |d, a, _| a64::dup_s(d, a, 2)),
    ([3, 3, 3, 3], |d, a, _| a64::dup_s(d, a, 3)),
];

/// How four elements are put in order by at the most two of `ORDERS` and some put
/// in one by one, whatever the registers (R300). Registers: 0 is the first source, 1
/// the second, 2 what the first instruction made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Recipe {
    /// The first instruction, by its place in `ORDERS`, and its two registers.
    first: (u8, u8, u8),
    then: Then,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Then {
    Nothing,
    Order(u8, u8, u8),
    /// The elements, a bit each, still to be put in.
    Put(u8),
}

/// The elements by number that `by` asks for: the first source's 0 to 3, and the
/// second's 4 to 7 if it is another register.
fn wanted(one: bool, by: u8) -> [u8; 4] {
    [0, 1, 2, 3].map(|i| (by >> (2 * i) & 3) + if i < 2 || one { 0 } else { 4 })
}

/// The recipe for a byte, of `one` register or of two: looked for the first time it
/// is asked for, and kept. (The search is some thousands of steps, and a sort has
/// hundreds of these.)
fn recipe(one: bool, by: u8) -> Recipe {
    static KNOWN: [[std::sync::OnceLock<Recipe>; 256]; 2] = [const { [const { std::sync::OnceLock::new() }; 256] }; 2];
    *KNOWN[one as usize][by as usize].get_or_init(|| look_for(one, by))
}

/// One of `ORDERS` if one does it; else two, the second of what the first made; else
/// whichever of them gives the most of the elements where they are to be, and the
/// others put in.
fn look_for(one: bool, by: u8) -> Recipe {
    let want = wanted(one, by);
    let made = |o: u8, x: &[u8; 4], y: &[u8; 4]| ORDERS[o as usize].0.map(|i| if i < 4 { x[i as usize] } else { y[i as usize - 4] });
    let sources = [[0, 1, 2, 3], [4, 5, 6, 7]];
    let many = if one { 1 } else { 2 };
    let orders = || 0..ORDERS.len() as u8;
    let firsts = || orders().flat_map(move |o| (0..many).flat_map(move |x| (0..many).map(move |y| (o, x, y))));
    let first_made = |(o, x, y): (u8, u8, u8)| made(o, &sources[x as usize], &sources[y as usize]);
    if let Some(first) = firsts().find(|&f| first_made(f) == want) {
        return Recipe { first, then: Then::Nothing };
    }
    for first in firsts() {
        let have = [sources[0], sources[1], first_made(first)];
        for o in orders() {
            for other in (0..many).chain([2]) {
                for (x, y) in [(2, other), (other, 2)] {
                    if made(o, &have[x as usize], &have[y as usize]) == want {
                        return Recipe { first, then: Then::Order(o, x, y) };
                    }
                }
            }
        }
    }
    let wrong = |f| {
        let have = first_made(f);
        (0..4).filter(|&i| have[i] != want[i]).fold(0u8, |bits, i| bits | 1 << i)
    };
    let first = firsts().min_by_key(|&f| wrong(f).count_ones()).unwrap();
    Recipe { first, then: Then::Put(wrong(first)) }
}

/// `Emit::shuffle`'s instructions (R300).
fn shuffle_words(d: u8, a: u8, b: u8, by: u8, t: u8) -> Vec<u32> {
    let put = |to: u8, i: u32| a64::ins_s(to, i, if i < 2 { a } else { b }, by as u32 >> (2 * i) & 3);
    // The first source as it is, or all but one element of it.
    let want = wanted(a == b, by);
    let mut not_there = (0..4u32).filter(|&i| want[i as usize] != i as u8);
    match (not_there.next(), not_there.next()) {
        (None, _) if d == a => return vec![],
        (None, _) => return vec![a64::vlogic(VLogic::Orr, d, a, a)],
        (Some(i), None) if d == a => return vec![put(d, i)],
        _ => {}
    }
    let Recipe { first: (o, x, y), then } = recipe(a == b, by);
    let order = |o: u8, d: u8, x: u8, y: u8| ORDERS[o as usize].1(d, [a, b, t][x as usize], [a, b, t][y as usize]);
    match then {
        Then::Nothing => vec![order(o, d, x, y)],
        Then::Order(o2, x2, y2) => vec![order(o, t, x, y), order(o2, d, x2, y2)],
        Then::Put(bits) => {
            let to = if d == a || d == b { t } else { d };
            let mut words = vec![order(o, to, x, y)];
            words.extend((0..4).filter(|i| bits >> i & 1 != 0).map(|i| put(to, i)));
            if to != d {
                words.push(a64::vlogic(VLogic::Orr, d, to, to));
            }
            words
        }
    }
}

/// A check of what an operation made, whose jump goes to `Emit::mend` (R298; R303
/// of every element):
/// where the jump is, the precision, the first operand and the second.
struct Mend {
    jump: usize,
    double: bool,
    a: Option<u8>,
    b: u8,
    /// Of every element (R303): the register to work in, and the upper halves if
    /// there are any, their result in VX (the lower halves' is in V0 then too).
    packed: Option<(u8, Option<(Option<u8>, u8)>)>,
    /// Of an FMA (R306), the addend and its upper half: an operand after the two.
    c: Option<u8>,
    high_c: Option<u8>,
    /// The addend was seen to be no number before the host was asked, and the FMA
    /// is done here: of every element, whether the product is taken off, and where
    /// the addend's sign is turned (`Emit::fma_packed`). (Of one number nothing is
    /// done: the result is one of the three.)
    again: Option<(bool, u8)>,
    /// The word to come back to, if it is not the one after the jump.
    back: Option<usize>,
}

/// What a block knows of a vector register (`Emit::numbers`): no element of its
/// lower half, or of its upper, is other than a number, read as doubles or as
/// singles.
fn numbers_in(double: bool, upper: bool) -> u8 {
    1 << (double as u8 | (upper as u8) << 1)
}

/// What `w` adds to register `r` if it is an ADD or a SUB of 64 bits of an
/// immediate, not setting the flags, of the register to itself (R148).
fn moved_by(w: u32, r: u8) -> Option<i64> {
    let to_itself = w & 31 == r as u32 && w >> 5 & 31 == r as u32;
    if w & 0xbf80_0000 != 0x9100_0000 || !to_itself {
        return None;
    }
    let imm = (w >> 10 & 0xfff) as i64 * if w >> 22 & 1 != 0 { 4096 } else { 1 };
    Some(if w >> 30 & 1 != 0 { -imm } else { imm })
}

/// Whether `w`, at `here`, is a jump to a place in `[start, end]` (R146). A jump
/// that is not written yet (a distance of nothing) goes out of the block.
fn jumps_within(w: u32, here: usize, start: usize, end: usize) -> bool {
    let distance = if w & 0xfc00_0000 == 0x1400_0000 {
        ((w << 6) as i32) >> 6
    } else if w & 0xff00_0010 == 0x5400_0000 || w & 0x7e00_0000 == 0x3400_0000 {
        ((w << 8) as i32) >> 13
    } else if w & 0x7e00_0000 == 0x3600_0000 {
        ((w << 13) as i32) >> 18
    } else {
        return false;
    };
    let to = here as i64 + distance as i64;
    distance != 0 && to >= start as i64 && to <= end as i64
}

/// The general register an instruction writes, if it is an ADD or a SUB of
/// registers and constants alone or a LEA, of 32 or 64 bits: what may stand
/// between a chain's operations (R295).
fn adds_to(op: u16, ins: &Ins) -> Option<u8> {
    match (op, ins.rm) {
        _ if ins.size < 32 => None,
        (0x01 | 0x29, Rm::Reg(d)) => Some(d),
        (0x03 | 0x2b, Rm::Reg(_)) => Some(ins.reg),
        (0x81 | 0x83, Rm::Reg(d)) if matches!(ins.reg & 7, 0 | 5) => Some(d),
        (0x8d, _) => Some(ins.reg),
        _ => None,
    }
}

/// Whether an instruction proves RSP by its own access (R208): PUSH and CALL store
/// at RSP less 8 before they move it there, POP and RET load at RSP before they add
/// 8 (the memory's last page is never mapped), LEAVE loads at RBP. Where the access
/// did not fault, RSP after it is within the guest's memory. (Not POP into RSP.)
fn proves_rsp(ins: &Ins) -> bool {
    match ins.op {
        0x50..=0x57 | 0x68 | 0x6a | 0xe8 | 0xc3 | 0xc9 => true,
        0x58..=0x5f => ins.reg != RSP,
        0xff => matches!(ins.reg & 7, 2 | 6),
        _ => false,
    }
}

/// The instruction of a lookup that takes an address's low `bits` for its place.
pub fn lookup_word(bits: u32) -> u32 {
    a64::ubfx(T1, T0, 0, bits)
}

/// Whether generated code looks at an address before it uses it (ADR 0024): the
/// checks of R143, R208 and R119, written only with `--strict-memory`. The unit
/// tests have them, but for a thread that says it is without (`LOOSE`).
pub static STRICT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(cfg!(test));

#[cfg(test)]
thread_local! {
    pub static LOOSE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn strict() -> bool {
    #[cfg(test)]
    if LOOSE.get() {
        return false;
    }
    STRICT.load(std::sync::atomic::Ordering::Relaxed)
}

/// For `--jit-count` (R076): whether blocks are written with counters, and the
/// counters, each a word of memory that generated code adds one to. A block has one
/// at its beginning and one at each way out before its last instruction.
pub static COUNTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub const COUNTERS: usize = 1 << 22;
pub static mut COUNTS: [u64; COUNTERS] = [0; COUNTERS];
static NEXT_COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A new counter, if one is left.
fn new_counter() -> Option<u32> {
    let n = NEXT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    (n < COUNTERS).then_some(n as u32)
}

/// What a block that uses the XMM registers begins with: if none has loaded them since
/// the way in, they are loaded (the lower halves of the host's v8 to v15, which are
/// its caller's, kept first), and the way out is told to store them (ADR 0015, point
/// 1, as built in R020).
///
/// And MXCSR is looked at there, once for each way in (R116): a block's float
/// arithmetic is the host's, which rounds to the nearest and takes denormals as they
/// are. Where MXCSR says otherwise (its rounding, or either of its two bits for
/// denormals) the block is left at its beginning for the interpreter, which does as
/// MXCSR says. (MXCSR changes only by instructions the interpreter runs, each of
/// which ends a way in.) The host's flags of floats are cleared: the way out adds
/// what the blocks raise in them to MXCSR's.
fn load_xmm(rip: u64, ordered: bool) -> Vec<u32> {
    const SP: u8 = 31;
    let mut w = vec![a64::mem_imm(Size::X, Op::Load, T0, SP, XMM_LOADED), 0];
    // MXCSR's bits 6 (denormals as zeros), 13 and 14 (the rounding), 15 (results
    // flushed to zero), and any of its masks of exceptions clear (bits 7 to 12,
    // R164): any of them, and the way out is taken, as `bail_out` has it.
    w.push(a64::mem_imm(Size::W, Op::Load, T0, CPU, offset_of!(Cpu, mxcsr) as u32));
    w.push(a64::movz(false, T1, 0x1f80, 0));
    w.push(a64::logic(false, Logic::Eor, T0, T0, T1));
    w.push(a64::movz(false, T1, 0xffc0, 0));
    w.push(a64::logic(false, Logic::And, T0, T0, T1));
    let over = w.len();
    w.push(0);
    w.push(a64::mem_imm(Size::X, Op::Store, a64::ZR, CPU, offset_of!(Cpu, left_from) as u32));
    let mut out = [0; 4];
    let n = a64::mov_imm(T0, rip, &mut out);
    w.extend(&out[..n]);
    w.push(a64::mem_imm(Size::X, Op::Store, T0, CPU, offset_of!(Cpu, rip) as u32));
    w.push(a64::movz(true, REASON, LEFT_FOR_THE_INTERPRETER as u16, 0));
    if ordered {
        w.push(a64::mem_imm(Size::X, Op::Load, T1, CPU, offset_of!(Cpu, way_out) as u32));
        w.push(a64::br(T1));
    } else {
        w.push(a64::br(HOST));
    }
    w[over] = a64::cbz(false, false, T0, (w.len() - over) as i32);
    // msr fpsr, xzr
    w.push(0xd51b_443f);
    for i in 0..4 {
        w.push(a64::stp_d(8 + 2 * i, 9 + 2 * i, SP, KEPT_D8 + 16 * i as u32));
    }
    w.push(a64::arith_imm(true, false, false, T0, CPU, offset_of!(Cpu, xmm) as u32, false));
    for i in 0..8 {
        w.push(a64::ldp_q(2 * i, 2 * i + 1, T0, 32 * i as u32));
    }
    w.push(a64::movz(true, T0, 1, 0));
    w.push(a64::mem_imm(Size::X, Op::Store, T0, SP, XMM_LOADED));
    // Over all of it, if they are loaded.
    w[1] = a64::cbz(true, true, T0, w.len() as i32 - 1);
    w
}

/// An operand that is a register or memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rm {
    Reg(u8),
    /// The address is `base + index << scale + disp`; with neither register, `disp`
    /// alone (an address relative to RIP is made that when the instruction is read).
    Mem { base: Option<u8>, index: Option<(u8, u32)>, disp: i64 },
}

/// One instruction as read: enough of it to translate, or it is not read at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ins {
    /// The opcode; one behind 0Fh has 100h added.
    op: u16,
    len: usize,
    /// The operand's size in bits: 8, 16, 32 or 64.
    size: u32,
    /// Whether there was a REX prefix (it changes which byte registers 4 to 7 are).
    rex: bool,
    /// ModRM's register field, or the register in the opcode's low bits.
    reg: u8,
    rm: Rm,
    /// The constant, with its sign; for a jump, where it goes.
    imm: i64,
    /// The segment a memory operand is relative to: 0 none, 1 FS, 2 GS. (The others
    /// are nothing in 64-bit code.)
    seg: u8,
    /// For an SSE instruction, the prefix that says which it is: 0 none, 1 66h,
    /// 2 F3h, 3 F2h (the interpreter's numbers). Else 0.
    pre: u8,
    /// Whether it was written behind VEX (R123): of 128 bits, W clear. Its opcode
    /// has 100h added behind 0Fh as the others have, 200h behind 0F 38h and 300h
    /// behind 0F 3Ah.
    vex: bool,
    /// The first source of an instruction behind VEX (the field vvvv; for a shift by
    /// a constant, the register written). Of a legacy one, `reg`: what is written
    /// is the first source.
    v: u8,
    /// Behind VEX with its length set: of 256 bits. The whole-register moves (R241);
    /// those that are element by element, VPMOVMSKB, the broadcasts (R242).
    long: bool,
    /// Whether it has LOCK (R323): the arithmetic of memory is then one act.
    lock: bool,
    /// Whether MOVS or STOS has its count, F3h (R323).
    rep: bool,
}

/// Is this opcode one that is translated behind VEX (R123)? Those of whole numbers
/// whose legacy forms are, those behind 0F 38h and 0F 3Ah, and of floats (R126) the
/// moves, the scalar arithmetic, the conversions, the comparisons that set the
/// flags, and the logic.
fn is_vex(op: u16) -> bool {
    matches!(op, 0x16f | 0x17f | 0x1db | 0x1df | 0x1eb | 0x1ef | 0x12b | 0x1e7 | 0x112 | 0x114 | 0x115 | 0x116 | 0x1d7 | 0x150) || is_three(op) || is_packed(op) || is_vex_float(op)
        // VSTMXCSR, VCMPSS and VCMPSD, and VBLENDVPS, VBLENDVPD and VPBLENDVB
        // (R249).
        || matches!(op, 0x1ae | 0x1c2 | 0x34a..=0x34c)
        // The halves to memory, the sums of neighbours, and ADDSUB (R272).
        || matches!(op, 0x113 | 0x117 | 0x17c | 0x1d0)
        // The conversions between 32-bit integers and singles (R282).
        || op == 0x15b
        // PEXTRW to a register (R287).
        || op == 0x1c5
}

/// BLENDVPS, BLENDVPD and PBLENDVB (R249): the legacy three, which choose by XMM0.
/// (Behind VEX these opcodes are no instructions of AVX's; its three are behind
/// 0F 3Ah, with the register that chooses in a byte after.)
fn is_blend_by_xmm0(op: u16) -> bool {
    matches!(op, 0x210 | 0x214 | 0x215)
}

/// The FMAs of one number (R248): 9, Bh, Dh and Fh in the low half of the opcode
/// (add, subtract, and the two with the product's sign turned), 9, Ah and Bh in
/// the high half (which operand is which). A Haswell's, and behind VEX alone.
fn is_fma(op: u16) -> bool {
    matches!(op, 0x290..=0x2bf) && op & 9 == 9
}

/// The FMAs of every element (R258): 8, Ah, Ch and Eh in the low half of the
/// opcode (as `is_fma`'s four, one less), and 6 and 7, which take the addend off
/// in every other element and add it in the rest (VFMADDSUB: off in the even
/// ones; VFMSUBADD: in the odd). A Haswell's, behind VEX alone, at 128 bits and
/// at 256.
fn is_fma_packed(op: u16) -> bool {
    matches!(op, 0x290..=0x2bf) && matches!(op & 0xf, 6 | 7 | 8 | 0xa | 0xc | 0xe)
}

/// BMI1 and BMI2 as the translator has them (R247), by the opcode behind VEX and
/// its pp: ANDN; BLSR, BLSMSK and BLSI; BZHI (PEXT and PDEP, with F3h and F2h,
/// are the interpreter's); MULX; BEXTR, SHLX, SARX and SHRX; RORX.
fn is_bmi(op: u16, pp: u8) -> bool {
    match op {
        0x2f2 | 0x2f3 | 0x2f5 => pp == 0,
        0x2f6 | 0x3f0 => pp == 3,
        0x2f7 => true,
        _ => false,
    }
}

/// The four that make every element of a register one element (R242): VPBROADCASTD
/// and Q, B and W. A Haswell's, and behind VEX alone.
fn is_broadcast(op: u16) -> bool {
    matches!(op, 0x258 | 0x259 | 0x278 | 0x279)
}

/// The packed arithmetic of floats that is translated at 256 bits (R256): SQRT,
/// ADD, MUL, SUB, MIN, DIV and MAX. AVX's own.
fn is_ymm_float(op: u16) -> bool {
    matches!(op, 0x151 | 0x158 | 0x159 | 0x15c..=0x15f)
}

/// Those translated at 256 bits alone (R256), AVX's own, with 66h: VPERMILPD by a
/// byte, VPERM2F128, and VBROADCASTSS and VBROADCASTSD.
fn is_ymm_own(op: u16) -> bool {
    matches!(op, 0x305 | 0x306 | 0x218 | 0x219)
}

/// Elements from anywhere in the 256 bits, of 256 bits alone and a Haswell's
/// (R268): VPERMPS and VPERMD by a register's numbers, VPERMQ and VPERMPD by a
/// byte.
fn is_ymm_across(op: u16) -> bool {
    matches!(op, 0x216 | 0x236 | 0x300 | 0x301)
}

/// The shifts of every element by a count in a register or in memory (R281):
/// PSRLW, PSRLD, PSRLQ; PSRAW, PSRAD; PSLLW, PSLLD, PSLLQ.
fn is_shift_by_count(op: u16) -> bool {
    matches!(op, 0x1d1..=0x1d3 | 0x1e1 | 0x1e2 | 0x1f1..=0x1f3)
}

/// The masked moves (R280), behind VEX alone and with memory: VMASKMOVPS and
/// VMASKMOVPD from memory (2Ch, 2Dh) and to it (2Eh, 2Fh), AVX's; VPMASKMOVD and
/// VPMASKMOVQ from it (8Ch) and to it (8Eh), a Haswell's, W saying quads.
fn is_masked_move(op: u16) -> bool {
    matches!(op, 0x22c..=0x22f | 0x28c | 0x28e)
}

/// 128 bits of memory to both halves, of 256 bits alone (R262): VBROADCASTF128
/// (AVX's) and VBROADCASTI128 (AVX2's).
fn is_ymm_twice(op: u16) -> bool {
    matches!(op, 0x21a | 0x25a)
}

/// Those that at 256 bits are their instruction of 128 bits on each half (R257):
/// PSHUFD, the shifts of every element by a constant (and the two by bytes),
/// PSHUFB, PALIGNR.
fn is_ymm_lane(op: u16) -> bool {
    matches!(op, 0x170..=0x173 | 0x200 | 0x30f)
}

/// A half of a YMM register put in or taken out, of 256 bits alone (R257):
/// VINSERTF128 and VEXTRACTF128 (AVX's), VINSERTI128 and VEXTRACTI128 (AVX2's).
fn is_ymm_half(op: u16) -> bool {
    matches!(op, 0x318 | 0x319 | 0x338 | 0x339)
}

/// Is this opcode one that is element by element, two vectors into one by one
/// instruction of the host's (`lanewise`)? The logic of a whole register, the
/// comparisons, the sums and differences, the smaller and the larger, the layings
/// side by side, and those of `one_of_the_hosts`. Of 256 bits each is the same on
/// each half (R242): the layings side by side too, which the machine does half by
/// half.
fn is_lanewise(op: u16) -> bool {
    matches!(
        op,
        0x114 | 0x115 | 0x154..=0x157 | 0x1db | 0x1df | 0x1eb | 0x1ef
            | 0x160..=0x162 | 0x164..=0x166 | 0x168..=0x16a | 0x16c | 0x16d | 0x174..=0x176 | 0x1d4 | 0x1da | 0x1de | 0x1f8..=0x1fe
    ) || one_of_the_hosts(op).is_some()
}

/// The host's instruction for one of `is_lanewise`: `d` from the first source `a`
/// and the operand `b`. PUNPCKL is ZIP1 and PUNPCKH is ZIP2; UNPCKLPS and its kin
/// (singles, or with 66h doubles) are as PUNPCKLDQ and its kin are (R129); ANDN is
/// not the first source, and the operand.
fn lanewise(op: u16, pre: u8, d: u8, a: u8, b: u8) -> u32 {
    if let Some((op, lane)) = one_of_the_hosts(op) {
        return a64::vec3(op, lane, d, a, b);
    }
    let (v3, lane) = match op {
        0x154 | 0x1db => return a64::vlogic(VLogic::And, d, a, b),
        0x155 | 0x1df => return a64::vlogic(VLogic::Bic, d, b, a),
        0x156 | 0x1eb => return a64::vlogic(VLogic::Orr, d, a, b),
        0x157 | 0x1ef => return a64::vlogic(VLogic::Eor, d, a, b),
        0x114 => (V3::Zip1, if pre == 1 { 3 } else { 2 }),
        0x115 => (V3::Zip2, if pre == 1 { 3 } else { 2 }),
        0x160..=0x162 => (V3::Zip1, op - 0x160),
        0x164..=0x166 => (V3::Cmgt, op - 0x164),
        0x168..=0x16a => (V3::Zip2, op - 0x168),
        0x16c => (V3::Zip1, 3),
        0x16d => (V3::Zip2, 3),
        0x174..=0x176 => (V3::Cmeq, op - 0x174),
        0x1d4 => (V3::Add, 3),
        0x1da => (V3::Umin, 0),
        0x1de => (V3::Umax, 0),
        0x1f8..=0x1fb => (V3::Sub, op - 0x1f8),
        0x1fc..=0x1fe => (V3::Add, op - 0x1fc),
        _ => unreachable!("not one that is element by element"),
    };
    a64::vec3(v3, lane_of(lane), d, a, b)
}

fn is_vex_float(op: u16) -> bool {
    matches!(op, 0x110 | 0x111 | 0x128 | 0x129 | 0x12a | 0x12c | 0x12e | 0x12f | 0x151 | 0x154..=0x15a | 0x15c..=0x15f | 0x16e | 0x17e | 0x1d6)
}

/// Is this opcode an SSE instruction that is translated (ADR 0015)?
fn is_sse(op: u16) -> bool {
    matches!(
        op,
        0x110 | 0x111 | 0x116 | 0x128 | 0x129 | 0x12a | 0x12c | 0x12e | 0x12f | 0x151 | 0x154..=0x15a | 0x15c..=0x15f
            | 0x16e | 0x16f | 0x17e | 0x17f | 0x1d6 | 0x1db | 0x1df | 0x1eb | 0x1ef
            | 0x112 | 0x1d7
            // PEXTRW to a register (R287).
            | 0x1c5
            // MOVMSKPS and MOVMSKPD (R269).
            | 0x150
            // The stores that go round the cache (R127): MOVNTPS, MOVNTPD, MOVNTDQ.
            | 0x12b | 0x1e7
            // UNPCKLPS, UNPCKLPD, UNPCKHPS, UNPCKHPD (R129).
            | 0x114 | 0x115
            // STMXCSR; CMPSS and CMPSD (R249).
            | 0x1ae | 0x1c2
            // MOVLPS, MOVLPD, MOVHPS and MOVHPD to memory; HADDPD and HADDPS;
            // ADDSUBPD and ADDSUBPS (R272).
            | 0x113 | 0x117 | 0x17c | 0x1d0
            // CVTDQ2PS, CVTPS2DQ and CVTTPS2DQ (R282).
            | 0x15b
    ) || is_packed(op)
}

/// The packed instructions of whole numbers (R021), and SHUFPS with them: PUNPCKL and
/// PUNPCKH of each size, PCMPGT and PCMPEQ, PSHUFD, the shifts by a constant, PADD
/// and PSUB of each size, PMULUDQ.
fn is_packed(op: u16) -> bool {
    matches!(op, 0x160..=0x162 | 0x164..=0x166 | 0x168..=0x16a | 0x16c | 0x16d | 0x170..=0x176 | 0x1c6 | 0x1d4 | 0x1da | 0x1de | 0x1f4 | 0x1f8..=0x1fe)
        || one_of_the_hosts(op).is_some()
        // PACKSSWB, PACKUSWB, PACKSSDW (R272).
        || matches!(op, 0x163 | 0x167 | 0x16b)
        || is_shift_by_count(op)
}

/// The packed instructions of whole numbers that are one instruction of the host's,
/// two vectors into one element by element, and which and of what width (R129):
/// the saturated sums and differences, the rounded means, the smaller and the
/// larger, the lower halves of products.
fn one_of_the_hosts(op: u16) -> Option<(V3, Lane)> {
    Some(match op {
        0x1d5 => (V3::Mul, Lane::H),
        0x1d8 => (V3::Uqsub, Lane::B),
        0x1d9 => (V3::Uqsub, Lane::H),
        0x1dc => (V3::Uqadd, Lane::B),
        0x1dd => (V3::Uqadd, Lane::H),
        0x1e0 => (V3::Urhadd, Lane::B),
        0x1e3 => (V3::Urhadd, Lane::H),
        0x1e8 => (V3::Sqsub, Lane::B),
        0x1e9 => (V3::Sqsub, Lane::H),
        0x1ea => (V3::Smin, Lane::H),
        0x1ec => (V3::Sqadd, Lane::B),
        0x1ed => (V3::Sqadd, Lane::H),
        0x1ee => (V3::Smax, Lane::H),
        // Behind 0F 38h: the comparisons of 64 bits, the rest of the smaller and
        // the larger, and the products of 32 bits.
        0x229 => (V3::Cmeq, Lane::D),
        0x237 => (V3::Cmgt, Lane::D),
        0x238 => (V3::Smin, Lane::B),
        0x239 => (V3::Smin, Lane::S),
        0x23a => (V3::Umin, Lane::H),
        0x23b => (V3::Umin, Lane::S),
        0x23c => (V3::Smax, Lane::B),
        0x23d => (V3::Smax, Lane::S),
        0x23e => (V3::Umax, Lane::H),
        0x23f => (V3::Umax, Lane::S),
        0x240 => (V3::Mul, Lane::S),
        _ => return None,
    })
}

/// Is it one with this prefix?
fn sse_with(op: u16, pre: u8) -> bool {
    match op {
        // The moves of 128 bits and of a low element; the scalar ones by F3h and F2h.
        0x110 | 0x111 => pre < 4,
        // MOVAPS and MOVAPD, UCOMIS and COMIS, and the logic of the whole register;
        // MOVHPS and MOVHPD from memory, MOVLHPS between registers.
        0x114 | 0x115 | 0x128 | 0x129 | 0x12b | 0x12e | 0x12f | 0x154..=0x157 => pre < 2,
        // (And MOVSHDUP, SSE3's, with F3h: R272.)
        0x116 => pre < 2 || pre == 2 && !crate::cpu::v1(),
        // The halves to memory (R272).
        0x113 | 0x117 => pre < 2,
        // HADDPD and ADDSUBPD (66h), HADDPS and ADDSUBPS (F2h): SSE3's (R272).
        0x17c | 0x1d0 => matches!(pre, 1 | 3) && !crate::cpu::v1(),
        // MOVDQA and MOVDQU; MOVD and MOVQ out of a register (66h), MOVQ into one
        // (F3h).
        0x16f | 0x17f | 0x17e => pre == 1 || pre == 2,
        // MOVD and MOVQ into a register, MOVQ out of one, PAND, PANDN, POR, PXOR.
        0x16e | 0x1d6 | 0x1db | 0x1df | 0x1eb | 0x1ef | 0x1e7 => pre == 1,
        // PMOVMSKB; MOVLPS and MOVLPD from memory.
        0x1d7 => pre == 1,
        0x150 => pre < 2,
        // (And MOVSLDUP with F3h and MOVDDUP with F2h, SSE3's: R272.)
        0x112 => pre < 2 || pre < 4 && !crate::cpu::v1(),
        // The scalar conversions; the arithmetic, scalar and packed (R255).
        0x12a | 0x12c => pre == 2 || pre == 3,
        // (And CVTPS2PD and CVTPD2PS: R272.)
        0x15a => pre < 4,
        // (And between 32-bit integers and singles, with none, 66h and F3h: R282.)
        0x15b => pre < 3,
        // (R287.) PEXTRW of an XMM register has 66h (without, of an MMX one).
        0x1c5 => pre == 1,
        0x151 | 0x158 | 0x159 | 0x15c..=0x15f => true,
        // SHUFPS has no prefix; the packed integers have 66h (without it they are the
        // MMX registers', and PSHUFD is another shuffle with F3h and with F2h).
        // (And SHUFPD, with 66h: R204.)
        0x1c6 => pre <= 1,
        // (R274.) PSHUFD with 66h; with F3h PSHUFHW and with F2h PSHUFLW.
        0x170 => matches!(pre, 1..=3),
        // STMXCSR has no prefix; the comparisons are of one number with F3h and
        // F2h, and packed without and with 66h (R255).
        0x1ae => pre == 0,
        0x1c2 => true,
        op if is_packed(op) => pre == 1,
        _ => false,
    }
}

/// Does this instruction's translation spend the host's flags without setting x86's:
/// the arithmetic and the conversion to an integer, which test their result with
/// them (ADR 0015, point 2), and the smaller and the larger, which are a comparison?
/// (Not the conversions between doubles and singles, which test nothing: R305.)
/// (And a comparison of a kind that the host's does not make as x86's: R269.)
fn sse_spends_flags(op: u16, imm: i64) -> bool {
    matches!(op, 0x12c | 0x151 | 0x158 | 0x159 | 0x15c..=0x15f | 0x17c | 0x1d0 | 0x308..=0x30b) || is_fma(op) || is_fma_packed(op) || op == 0x1c2 && !compares_as_the_hosts(imm as u8)
}

/// Is this kind of comparison of floats one that the host's instruction makes
/// with x86's signal (R269)? The first eight are: equality and the two of
/// order say nothing of what is quietly not a number, the two of less do. And
/// the four of greater that signal. The rest signal where the host's would not,
/// or not where it would: those are made of what the host has that does
/// (`Emit::compare_into`: R309).
fn compares_as_the_hosts(kind: u8) -> bool {
    matches!(kind, 0..=7 | 9 | 10 | 13 | 14)
}

/// What has been read (R310): the instruction that some bytes at an address are,
/// or that they are none that is translated. The reading on for dead flags reads
/// what the block's own instructions are, and what the readings on of the blocks
/// before it have read, several times each: a sixth of a short process's time was
/// the reading. An instruction is what its bytes and its address make it (and the
/// CPU that r64m is), so a slot is good for as long as the bytes are the same,
/// whatever was written to the guest's code between.
pub struct Read {
    slots: Box<[Slot; READ_SLOTS]>,
}

/// The address, how many bytes there were and which CPU r64m is, the bytes (the
/// first eight and the last eight of fifteen), and what they were read as.
type Slot = (u64, u8, [u64; 2], Option<Ins>);

const READ_SLOTS: usize = 1024;

impl Default for Read {
    fn default() -> Read {
        // (Not built on the stack and moved: it is a hundred thousand bytes.)
        let slots: Box<[Slot]> = vec![(0, 0, [0; 2], None); READ_SLOTS].into_boxed_slice();
        Read { slots: slots.try_into().ok().unwrap() }
    }
}

impl Read {
    /// The instruction at `at` in the guest's memory (`read`).
    fn once(&mut self, m: &Mem, at: u64) -> Option<Ins> {
        let (code, have) = m.code_at(at);
        let bytes = unsafe { std::slice::from_raw_parts(code, have) };
        // (An empty slot is of no bytes at address zero, which are no instruction.)
        let key = if have == 15 {
            [u64::from_le_bytes(bytes[..8].try_into().unwrap()), u64::from_le_bytes(bytes[7..].try_into().unwrap())]
        } else {
            let mut all = [0u8; 15];
            all[..have].copy_from_slice(bytes);
            [u64::from_le_bytes(all[..8].try_into().unwrap()), u64::from_le_bytes(all[7..].try_into().unwrap())]
        };
        let which = have as u8 | (crate::cpu::haswell() as u8) << 4 | (crate::cpu::v1() as u8) << 5;
        let slot = &mut self.slots[at as usize % READ_SLOTS];
        if (slot.0, slot.1, slot.2) != (at, which, key) {
            *slot = (at, which, key, read(bytes, at));
        }
        slot.3
    }
}

/// Reads the instruction at `rip` from its bytes, if it is one of those translated.
///
/// An opcode for 8-bit operands is given back as its neighbour for larger ones with
/// `size` 8 (00h as 01h, 88h as 89h, F6h as F7h and so on), so that what follows has
/// one opcode for each instruction.
fn read(bytes: &[u8], rip: u64) -> Option<Ins> {
    let mut at = 0;
    let mut next = |n: usize| -> Option<u64> {
        let b = bytes.get(at..at + n)?;
        at += n;
        let mut v = [0u8; 8];
        v[..n].copy_from_slice(b);
        Some(u64::from_le_bytes(v))
    };
    // The prefixes that are read: 66h (16 bits), F3h (kept for the few opcodes it is
    // allowed before), F2h (before an SSE opcode only), and the segments that do
    // nothing in 64-bit code. Then REX.
    let (mut p66, mut f3, mut f2) = (false, false, false);
    // 67h (addresses of 32 bits) is read where there is no address for it to change:
    // hand-written code pads with it (R043).
    let mut p67 = false;
    // LOCK is read before the one instruction that is translated as one act whether
    // it has it or not (CMPXCHG of memory), and before XCHG, which is one without.
    let mut lock = false;
    let mut prefixed = false;
    let mut seg = 0;
    let mut b = next(1)? as u8;
    loop {
        match b {
            0xf0 => lock = true,
            0x66 => p66 = true,
            0xf3 => f3 = true,
            0xf2 => f2 = true,
            0x26 | 0x2e | 0x36 | 0x3e => {}
            0x67 => p67 = true,
            0x64 => seg = 1,
            0x65 => seg = 2,
            _ => break,
        }
        prefixed = true;
        b = next(1)? as u8;
    }
    let mut rex = 0;
    // VEX (R123), of two bytes or three: a prefix before it makes it no instruction,
    // and so does `--cpu=v1`; of 256 bits, or with W, it is the interpreter's. Its
    // three bits that REX has are written upside down, and so is vvvv.
    let mut vex = None;
    let mut long = false;
    // BMI (R247): behind VEX but of general registers, and not a vector
    // instruction to anything after this.
    let mut general = false;
    let mut op = if matches!(b, 0xc4 | 0xc5) {
        if prefixed || crate::cpu::v1() {
            return None;
        }
        let first = next(1)? as u8;
        let (map, last) = if b == 0xc5 { (1, first) } else { (first & 0x1f, next(1)? as u8) };
        if !(1..=3).contains(&map) {
            return None;
        }
        rex = 0x40 | (!first >> 7 & 1) << 2 | if b == 0xc4 { (!first >> 6 & 1) << 1 | (!first >> 5 & 1) } else { 0 };
        vex = Some((!last >> 3 & 15, last & 3));
        let op = (map as u16) << 8 | next(1)? as u16;
        // BMI (R247), to a Haswell: L clear, and W says 64 bits.
        if is_bmi(op, last & 3) {
            if last & 4 != 0 || !crate::cpu::haswell() {
                return None;
            }
            general = true;
            if last & 0x80 != 0 {
                rex |= 8;
            }
        }
        // Of 256 bits: the moves of a whole register (R241), and (R242) those
        // that are element by element, VPMOVMSKB and the four that make every
        // element one. Of these AVX's own are an Ivy Bridge's too (R256): the
        // moves, and the logic and the layings side by side of floats; with
        // them the packed arithmetic of floats, the two permutes by a byte and
        // the two that make every element the single or the double in memory.
        // Those of whole numbers are a Haswell's. Any other is the
        // interpreter's.
        if last & 4 != 0 {
            let pp = last & 3;
            let moves = match op {
                0x110 | 0x111 | 0x128 | 0x129 => pp < 2,
                0x16f | 0x17f => matches!(pp, 1 | 2),
                _ => false,
            };
            let avx = moves
                || matches!(op, 0x114 | 0x115 | 0x154..=0x157)
                || is_ymm_float(op) && pp < 2
                || (is_ymm_own(op) || matches!(op, 0x318 | 0x319 | 0x21a)) && pp == 1
                // (R258: the blends of floats by a register.)
                || matches!(op, 0x34a | 0x34b) && pp == 1
                // (R269: the masks of signs and the compares of floats; the
                // blends of floats by a byte and VPERMILPS by one.)
                || matches!(op, 0x150 | 0x1c2) && pp < 2
                || matches!(op, 0x30c | 0x30d | 0x304) && pp == 1
                // (R280: the masked moves of floats.)
                || matches!(op, 0x22c..=0x22f) && pp == 1
                // (R281: the doubling moves, and VZEROALL.)
                || matches!(op, 0x112 | 0x116) && pp == 2
                || op == 0x112 && pp == 3
                // (R282: the conversions between 32-bit integers and singles,
                // and the shuffles of floats.)
                || op == 0x15b && pp < 3
                || op == 0x1c6 && pp < 2
                || op == 0x177 && pp == 0;
            // (R257: those that are each half's, the halves of whole numbers and
            // VPERM2I128.)
            // (R258: the FMAs of every element, and the blend of bytes.)
            // (R262: VPMULUDQ, and VBROADCASTI128.)
            let avx2 = is_lanewise(op)
                || matches!(op, 0x1d7 | 0x1f4)
                || op == 0x25a && pp == 1
                || is_broadcast(op)
                || (is_ymm_lane(op) || matches!(op, 0x338 | 0x339 | 0x346 | 0x34c) || is_fma_packed(op)) && pp == 1
                // (R268: the permutes across the halves.)
                || is_ymm_across(op) && pp == 1
                // (R269: VPBLENDD.)
                || op == 0x302 && pp == 1
                // (R280: the masked moves of whole numbers.)
                || matches!(op, 0x28c | 0x28e) && pp == 1
                // (R281: the packs, and the shifts by a count.)
                || (matches!(op, 0x163 | 0x167 | 0x16b | 0x22b) || is_shift_by_count(op)) && pp == 1;
            if !(avx || avx2 && crate::cpu::haswell()) {
                return None;
            }
            long = true;
        }
        // VZEROUPPER (R241; an Ivy Bridge's too, R256): nothing follows the
        // opcode, and it is not one of the vector instructions here (it loads no
        // XMM register).
        // (VZEROALL, R281, is the same bytes with L set, and is one of the
        // vector instructions: it writes every XMM register.)
        if op == 0x177 {
            if last & 3 != 0 || last >> 3 & 15 != 15 {
                return None;
            }
            let len = at;
            return Some(Ins { op, len, size: 32, rex: false, reg: 0, rm: Rm::Reg(0), imm: 0, seg: 0, pre: 0, vex: long, v: 0, long, lock: false, rep: false });
        }
        if !(general || is_vex(op) || op == 0x304 || (is_broadcast(op) || is_fma(op) || is_fma_packed(op) || op == 0x302) && crate::cpu::haswell() || long && (is_ymm_own(op) || is_ymm_half(op) || is_ymm_twice(op) || is_ymm_across(op) || op == 0x346) || is_masked_move(op) && (op < 0x280 || crate::cpu::haswell())) {
            return None;
        }
        // (The permutes across the halves are of 256 bits alone; the two by a
        // byte are with W, the two by a register without: R268.)
        if is_ymm_across(op) && !(long && b == 0xc4 && (last & 0x80 != 0) == (op >= 0x300)) {
            return None;
        }
        // W: 64 bits for the four with a general register or an integer in
        // memory (CVTSI2SS and SD, CVTTSS2SI and SD, MOVD into and out of a
        // register); before any other it is the interpreter's.
        if !general && b == 0xc4 && last & 0x80 != 0 {
            // (And an FMA's, where it says doubles: R248.)
            // (And VPMASKMOV's, where it says quads: R280.)
            if !(matches!(op, 0x12a | 0x12c | 0x16e | 0x300 | 0x301 | 0x28c | 0x28e | 0x316) || op == 0x17e && last & 3 == 1 || is_fma(op) || is_fma_packed(op)) {
                return None;
            }
            rex |= 8;
        }
        // BMI's opcodes are given numbers of their own, 400h and 500h, clear of
        // the vector instructions of the same maps.
        if general { op + 0x200 } else { op }
    } else {
        if b & 0xf0 == 0x40 {
            rex = b;
            b = next(1)? as u8;
        }
        match (b, if b == 0x0f { next(1)? as u16 } else { 0 }) {
            // The opcodes behind 0F 38h and 0F 3Ah (R125): none of them under
            // `--cpu=v1`, and only those that are translated.
            (0x0f, map @ (0x38 | 0x3a)) => {
                let op = (if map == 0x38 { 0x200 } else { 0x300 }) | next(1)? as u16;
                // MOVBE (R278), a Haswell's: of general registers, and so given
                // numbers among the general ones, which no bytes spell (0F 38h
                // and 0F 3Ah are the maps). With 66h it is of 16 bits and the
                // interpreter's; with F2h these are CRC32.
                if matches!(op, 0x2f0 | 0x2f1) && !(p66 || f3 || f2 || lock) && crate::cpu::haswell() {
                    if op == 0x2f0 { 0x138 } else { 0x13a }
                } else {
                    if crate::cpu::v1() || !(is_three(op) || is_blend_by_xmm0(op)) {
                        return None;
                    }
                    op
                }
            }
            (0x0f, second) => 0x100 | second,
            _ => b as u16,
        }
    };
    // The opcodes that are their neighbour with 8-bit operands.
    let byte = matches!(op, 0x00..=0x3f | 0x80 | 0x84 | 0x88 | 0x8a | 0xa4 | 0xa8 | 0xaa | 0xc0 | 0xc6 | 0xd0 | 0xf6) && op & 1 == 0;
    if byte {
        op |= 1;
    }
    // An SSE opcode's prefix says which instruction it is, not how wide: `size` is
    // that of its general register or integer in memory, if it has one.
    let sse = !general && (vex.is_some() || is_sse(op) || op >= 0x200);
    let pre = match (p66, f3, f2) {
        _ if vex.is_some() => vex.map_or(0, |(_, pp)| pp),
        (false, false, false) => 0,
        (true, false, false) => 1,
        (false, true, false) => 2,
        (false, false, true) => 3,
        _ => 4,
    };
    // SETcc writes a byte.
    let size = match (byte || matches!(op, 0x190..=0x19f | 0xb0..=0xb7), rex & 8 != 0, p66 && !sse) {
        (true, _, _) => 8,
        (_, true, _) => 64,
        (_, _, true) => 16,
        _ => 32,
    };
    // TZCNT and LZCNT: F3h says which instruction it is, to a Haswell.
    let counts = f3 && matches!(op, 0x1bc | 0x1bd) && crate::cpu::haswell();
    let mut ins = Ins { op, len: 0, size, rex: rex != 0, reg: 0, rm: Rm::Reg(0), imm: 0, seg, pre: if sse || counts || general { pre } else { 0 }, vex: vex.is_some() && !general, v: 0, long, lock, rep: f3 };

    // What follows the opcode: a ModRM byte, and a constant of how many bytes (for
    // the opcodes whose constant is as wide as the operand, 4 at most).
    let whole = match size {
        8 => 1,
        16 => 2,
        _ => 4,
    };
    let (modrm, mut imm) = match op {
        // The shuffles and the shifts by a constant have a byte after the operand.
        // (And the comparisons, which one; and the blends behind VEX, by which
        // register: R249.)
        // (And the two permutes of 256 bits, by which elements or halves: R256.)
        0x170..=0x173 | 0x1c2 | 0x1c6 | 0x30f | 0x322 | 0x344 | 0x34a..=0x34c | 0x305 | 0x306 => (true, 1),
        // (And the extractions, by which element: R287.)
        0x314..=0x317 | 0x1c5 => (true, 1),
        // (And the halves of 256 bits, by which half: R257.)
        0x318 | 0x319 | 0x338 | 0x339 | 0x346 => (true, 1),
        // (And VPERMQ and VPERMPD, by which elements: R268.)
        0x300 | 0x301 => (true, 1),
        // (And the blends by a byte and VPERMILPS by one: R269.)
        0x30c | 0x30d | 0x302 | 0x304 => (true, 1),
        // (And the roundings, by which way: R272.)
        0x308..=0x30b => (true, 1),
        _ if sse => (true, 0),
        // BMI (R247); RORX has its count in a byte.
        0x4f2 | 0x4f3 | 0x4f5 | 0x4f6 | 0x4f7 => (true, 0),
        0x5f0 => (true, 1),
        // SHLD and SHRD by a constant (R123, R125).
        0x1a4 | 0x1ac => (true, 1),
        0x01 | 0x03 | 0x09 | 0x0b | 0x21 | 0x23 | 0x29 | 0x2b | 0x31 | 0x33 | 0x39 | 0x3b => (true, 0),
        0x11 | 0x13 | 0x19 | 0x1b => (true, 0),
        0x1c8..=0x1cf => (false, 0),
        0x63 | 0x85 | 0x87 | 0x89 | 0x8b | 0x8d | 0xd1 | 0xd3 | 0xf7 | 0xff => (true, 0),
        // MOVBE (R278).
        0x138 | 0x13a => (true, 0),
        // CMPXCHG; MOVS and STOS (with a count: see below).
        0x1b1 => (true, 0),
        0xa5 | 0xab => (false, 0),
        0x11e | 0x11f | 0x1b6 | 0x1b7 | 0x1b8 | 0x1bc | 0x1bd | 0x1be | 0x1bf => (true, 0),
        // BT, BTS, BTR, BTC by a register; by a constant (a group).
        0x1a3 | 0x1ab | 0x1b3 | 0x1bb => (true, 0),
        0x1ba => (true, 1),
        0x140..=0x14f | 0x190..=0x19f | 0x1af => (true, 0),
        0x81 | 0xc7 | 0x69 => (true, whole),
        0x83 | 0xc1 | 0x6b => (true, 1),
        // The arithmetic of the A register and a constant, and TEST of them.
        0x05 | 0x0d | 0x15 | 0x1d | 0x25 | 0x2d | 0x35 | 0x3d | 0xa9 => (false, whole),
        0x50..=0x5f | 0x90..=0x97 | 0x98 | 0x99 | 0xc3 | 0xc9 => (false, 0),
        // PREFETCH and its neighbours: hints.
        0x118 => (true, 0),
        0x68 | 0xe8 | 0xe9 | 0x180..=0x18f => (false, 4),
        0x6a | 0x70..=0x7f | 0xeb => (false, 1),
        0xb8..=0xbf => (false, if size == 64 { 8 } else { 4 }),
        // MOV of a byte register and a constant (R323).
        0xb0..=0xb7 => (false, 1),
        _ => return None,
    };
    let mut relative = false;
    if modrm {
        let m = next(1)? as u8;
        let (md, rm) = (m >> 6, m & 7);
        ins.reg = m >> 3 & 7 | (rex & 4) << 1;
        if md == 3 {
            ins.rm = Rm::Reg(rm | (rex & 1) << 3);
        } else {
            let (mut base, mut index, mut disp) = (None, None, 0i64);
            if rm == 4 {
                let s = next(1)? as u8;
                let i = s >> 3 & 7 | (rex & 2) << 2;
                if i != 4 {
                    index = Some((i, (s >> 6) as u32));
                }
                if s & 7 == 5 && md == 0 {
                    disp = next(4)? as u32 as i32 as i64;
                } else {
                    base = Some(s & 7 | (rex & 1) << 3);
                }
            } else if rm == 5 && md == 0 {
                disp = next(4)? as u32 as i32 as i64;
                relative = true;
            } else {
                base = Some(rm | (rex & 1) << 3);
            }
            match md {
                1 => disp += next(1)? as u8 as i8 as i64,
                2 => disp += next(4)? as u32 as i32 as i64,
                _ => {}
            }
            if p67 {
                return None;
            }
            ins.rm = Rm::Mem { base, index, disp };
        }
        // F7h has a constant only as TEST.
        if op == 0xf7 && ins.reg & 7 == 0 {
            imm = whole;
        }
    } else {
        ins.reg = (op as u8 & 7) | (rex & 1) << 3;
    }
    ins.v = vex.map_or(ins.reg, |(v, _)| v);
    ins.imm = match imm {
        0 => 0,
        1 => next(1)? as u8 as i8 as i64,
        2 => next(2)? as u16 as i16 as i64,
        4 => next(4)? as u32 as i32 as i64,
        _ => next(8)? as i64,
    };
    ins.len = at;
    let end = rip.wrapping_add(at as u64);
    if relative {
        if let Rm::Mem { disp, .. } = &mut ins.rm {
            *disp = disp.wrapping_add(end as i64);
        }
    }
    // A jump's constant is how far from the instruction's end.
    if matches!(op, 0xe8 | 0xe9 | 0xeb | 0x70..=0x7f | 0x180..=0x18f) {
        ins.imm = end.wrapping_add(ins.imm as u64) as i64;
    }
    if sse {
        // Of the shifts by a constant: of a register, to the right without and with
        // the sign and to the left (fields 2, 4 and 6); of 64 bits not with the sign.
        let shift_ok = match op {
            0x171 | 0x172 => matches!(ins.rm, Rm::Reg(_)) && matches!(ins.reg & 7, 2 | 4 | 6),
            // (Fields 3 and 7 of 73h move the whole register by bytes.)
            0x173 => matches!(ins.rm, Rm::Reg(_)) && matches!(ins.reg & 7, 2 | 3 | 6 | 7),
            // (With 66h and a register it is no instruction.)
            // (With F3h it is MOVSHDUP, of a register or memory: R272.)
            0x116 => pre != 1 || matches!(ins.rm, Rm::Mem { .. }),
            // (Of two registers it is MOVHLPS, or no instruction.)
            // (MOVLPS and MOVLPD from memory; of two registers, without 66h, it is
            // MOVHLPS: R129.)
            // (With F3h and F2h it is MOVSLDUP and MOVDDUP, of either: R272.)
            0x112 => pre != 1 || matches!(ins.rm, Rm::Mem { .. }),
            0x12b | 0x1e7 | 0x113 | 0x117 => matches!(ins.rm, Rm::Mem { .. }),
            // The roundings (R272): those that say nothing of a number that was
            // not whole (bit 3), by the byte's rounding or MXCSR's; and with it
            // said, MXCSR's rounding (bit 2) or to the nearest, which is the
            // host's own in a block; and down, up and cut off with it said
            // (R282).
            0x308..=0x30b => (0..16).contains(&ins.imm),
            0x1d7 | 0x150 => matches!(ins.rm, Rm::Reg(_)),
            // (R287.) The extractions: not into RSP, whose register is not the
            // guest's number in every block; PEXTRW's older form is of registers.
            0x314..=0x317 => !matches!(ins.rm, Rm::Reg(RSP)),
            0x1c5 => matches!(ins.rm, Rm::Reg(_)) && ins.reg != RSP,
            // STMXCSR is field 3 of its group, to memory (R249).
            0x1ae => matches!(ins.rm, Rm::Mem { .. }) && ins.reg & 7 == 3,
            // The eight comparisons of SSE; the 24 more behind VEX are the
            // interpreter's.
            // (R269: behind VEX all 32.)
            0x1c2 => (0..8).contains(&ins.imm) || vex.is_some() && (0..32).contains(&ins.imm),
            // VBROADCASTSS and VBROADCASTSD from a register are a Haswell's.
            0x218 | 0x219 => matches!(ins.rm, Rm::Mem { .. }) || crate::cpu::haswell(),
            // VBROADCASTF128 and VBROADCASTI128 are from memory alone.
            0x21a | 0x25a => matches!(ins.rm, Rm::Mem { .. }),
            // The masked moves are with memory alone (R280).
            op if is_masked_move(op) => matches!(ins.rm, Rm::Mem { .. }),
            _ => true,
        };
        // Behind VEX: 66h for all but the two moves; a register in vvvv only where
        // the instruction has a first source (PSHUFD and the moves have none).
        if vex.is_some() {
            let scalar_of_registers = matches!(op, 0x110 | 0x111) && pre >= 2 && matches!(ins.rm, Rm::Reg(_));
            let named = match op {
                0x110 | 0x111 => scalar_of_registers,
                0x128 | 0x129 | 0x12b | 0x12c | 0x12e | 0x12f | 0x16e | 0x16f | 0x170 | 0x17e | 0x17f | 0x1d6 | 0x1d7 | 0x150 | 0x1e7 | 0x21c..=0x21e | 0x1ae => false,
                op if is_broadcast(op) => false,
                // VPERMILPD by a byte, VBROADCASTSS and VBROADCASTSD (R256).
                0x305 | 0x218 | 0x219 | 0x21a | 0x25a => false,
                // VEXTRACTF128 and VEXTRACTI128 (R257).
                0x319 | 0x339 => false,
                // VPERMQ and VPERMPD (R268).
                0x300 | 0x301 => false,
                // VPERMILPS by a byte (R269).
                0x304 => false,
                // The packed square root has one source; the scalar one keeps the
                // rest of another.
                0x151 => pre >= 2,
                // (R272.) So the conversions between singles and doubles; the
                // moves that double elements have one source and the loads of
                // a half two; a half to memory has one; the packed roundings
                // one and the scalar two.
                0x15a | 0x112 | 0x116 => if op == 0x15a { pre >= 2 } else { pre < 2 },
                0x113 | 0x117 | 0x308 | 0x309 => false,
                // (R282.) The conversions between integers and singles have one.
                0x15b => false,
                // (R287.) So the extractions.
                0x314..=0x317 | 0x1c5 => false,
                _ => true,
            };
            let pre_ok = if op >= 0x200 { pre == 1 } else { sse_with(op, pre) };
            // (R274.) The shuffles of four words are translated of 128 bits.
            if op == 0x170 && pre >= 2 && ins.long {
                return None;
            }
            // VPERMILPS by a byte is PSHUFD's shuffle (of 256 bits an Ivy
            // Bridge's too), and is translated as it from here on (R269).
            if op == 0x304 {
                ins.op = 0x170;
            }
            return (pre_ok && shift_ok && (named || ins.v == 0)).then_some(ins);
        }
        // Those behind 0F 38h and 0F 3Ah are of XMM registers with 66h.
        if op >= 0x200 {
            return (pre == 1 && shift_ok).then_some(ins);
        }
        return (sse_with(op, pre) && shift_ok).then_some(ins);
    }
    if general {
        // Not with RSP as a register (its register holds the host's address:
        // R214). vvvv (kept upside down: 0 is 1111b) names nothing for RORX; the
        // three of F3h are told apart by ModRM's field, which names no register.
        let field = ins.reg & 7;
        let ok = match op {
            0x4f3 => (1..=3).contains(&field) && ins.v != RSP,
            0x5f0 => ins.v == 0 && ins.reg != RSP,
            _ => ins.reg != RSP && ins.v != RSP,
        };
        return (ok && !matches!(ins.rm, Rm::Reg(RSP))).then_some(ins);
    }
    if f2 {
        return None;
    }
    // MOV of a byte register and a constant: read as C6h of that register (R323).
    if matches!(op, 0xb0..=0xb7) {
        (ins.op, ins.rm, ins.reg) = (0xc7, Rm::Reg(ins.reg), 0);
    }
    let op = ins.op;
    // The A register and a constant: read as the same instruction in its general form
    // (81h with the kind in the ModRM byte's field; F7h with field 0 for TEST).
    if matches!(op, 0x05 | 0x0d | 0x15 | 0x1d | 0x25 | 0x2d | 0x35 | 0x3d | 0xa9) {
        ins.reg = if op == 0xa9 { 0 } else { (op >> 3) as u8 };
        ins.op = if op == 0xa9 { 0xf7 } else { 0x81 };
        ins.rm = Rm::Reg(0);
    }
    let op = ins.op;
    let field = ins.reg & 7;
    let register = matches!(ins.rm, Rm::Reg(_));
    // An operand of 8 or 16 bits is translated for the arithmetic and the moves only.
    let small_ok = matches!(op, 0x01..=0x3b | 0x81 | 0x83 | 0x85 | 0x89 | 0x8b | 0xc1 | 0xc7 | 0xd1 | 0xf7 | 0x11e | 0x11f | 0x190..=0x19f | 0x90)
        // MOVS and STOS of bytes.
        || matches!(op, 0xa5 | 0xab) && size == 8;
    let small = size < 32;
    // ADC and SBB are translated at 32 and 64 bits.
    let with_carry = matches!(op, 0x11 | 0x13 | 0x19 | 0x1b) || matches!(op, 0x81 | 0x83) && matches!(field, 2 | 3);
    // F3h is REP RET before a return, part of ENDBR64 before the hint 0F 1Eh, and
    // nothing before BSF and BSR on a CPU without TZCNT and LZCNT.
    // And the count of MOVS and STOS.
    // (To a Haswell they are TZCNT and LZCNT: R233, and translated since R240.)
    // (And what makes 0F B8h POPCNT: R269.)
    let f3_ok = matches!(op, 0xc3 | 0x11e | 0xa5 | 0xab | 0x1bc | 0x1bd | 0x1b8);
    let locked_arithmetic = !small && (matches!(op, 0x01 | 0x09 | 0x21 | 0x29 | 0x31) && ins.reg != RSP || matches!(op, 0x81 | 0x83) && matches!(field, 0 | 1 | 4 | 5 | 6));
    // What is in the list above by its opcode but is not translated in this form.
    let refused = (small && !small_ok)
        || (small && with_carry)
        || (f3 && !f3_ok)
        // (And the arithmetic of 32 or 64 bits of memory that the host has as one
        // act, by a register that is not RSP or a constant: R323.)
        || (lock && !matches!(op, 0x1b1 | 0x87) && !locked_arithmetic)
        || (lock && register)
        || match op {
            // MOVS and STOS with a count (R054) or without (R323), addresses of 64
            // bits, the source in no segment.
            0xa5 | 0xab => p67 || seg != 0,
            // XCHG and CMPXCHG of memory, at 32 and 64 bits (R054): each is one act
            // of the host's. XCHG of two registers too (R204), which is three moves.
            0x87 => small,
            0x1b1 => register || small,
            // XCHG of the A register and another, at 32 and 64 bits (R204); 90h is
            // one only with R8 (else it is NOP, at any width).
            0x90 => small && rex & 1 != 0,
            0x91..=0x97 => small,
            // The one field of C7h that is MOV.
            0xc7 => field != 0,
            // LEA of a register is not an instruction.
            0x8d => register,
            // Nor is MOVBE between two registers; and not with RSP (its register
            // holds the host's address: R214).
            0x138 | 0x13a => register || ins.reg == RSP,
            // POPCNT is with F3h, at 32 and 64 bits, and not of RSP (R269).
            0x1b8 => !f3 || small || ins.reg == RSP || matches!(ins.rm, Rm::Reg(RSP)),
            // The bit tests of a register only (of memory the bit may lie outside
            // the operand); of the group, the four that are bit tests.
            0x1a3 | 0x1ab | 0x1b3 | 0x1bb => !register,
            // (And BT of memory by a constant, which is taken by the operand's
            // width and so names a bit of the operand: R318.)
            0x1ba => field < 4 || !register && field != 4,
            // Of FFh: INC and DEC at 32 and 64 bits, CALL and JMP through the operand,
            // PUSH.
            0xff => !(matches!(field, 2 | 4) || field < 2 && !small || field == 6 && !small),
            // A hint is of memory.
            0x118 => register,
            // Of F7h: TEST with a constant and NOT; NEG of a register, and MUL, IMUL,
            // DIV and IDIV, at 32 and 64 bits.
            0xf7 => !(matches!(field, 0 | 2) || field == 3 && register && !small || field >= 4 && !small),
            // The shifts and rotations of a register, not through the carry; of 8 and
            // 16 bits the shifts by a constant only.
            // (R274: and SHL, SHR and SAR of memory of 32 and 64 bits by a constant
            // that is not nothing.)
            0xc1 | 0xd1 | 0xd3 if !register => small || op == 0xd3 || field < 4 || op == 0xc1 && ins.imm as u32 & (size - 1) == 0,
            0xc1 | 0xd1 | 0xd3 => matches!(field, 2 | 3) || small && (op == 0xd3 || field < 2),
            // SHLD and SHRD of a register, at 32 and 64 bits, by a constant that is
            // not nothing.
            0x1a4 | 0x1ac => !register || small || ins.imm as u32 & (size - 1) == 0,
            _ => false,
        };
    if refused { None } else { Some(ins) }
}

/// What an instruction does to the flags, as far as a rotation before it needs to
/// know: a rotation changes two and leaves four, which the record cannot say, so it is
/// translated only where a later instruction of the block writes all six before
/// anything can read them.
enum Flags {
    /// Writes all six, whatever they were.
    All,
    /// ADC and SBB: reads the carry, then writes all six.
    Carry,
    /// Leaves them, or may leave them.
    Kept,
    /// Reads them, or leaves the block.
    Read,
}

fn flags_of(ins: &Ins) -> Flags {
    let field = ins.reg & 7;
    match ins.op {
        0x11 | 0x13 | 0x19 | 0x1b => Flags::Carry,
        0x81 | 0x83 if matches!(field, 2 | 3) => Flags::Carry,
        // INC and DEC keep the carry and write the rest: to what was before them
        // they are as ADC is, a reader of the carry and then a writer of all (their
        // record says the carry it was given).
        0xff if field < 2 => Flags::Carry,
        0xff if field == 6 => Flags::Kept,
        // UCOMIS and COMIS.
        0x12e | 0x12f => Flags::All,
        // BMI (R247): ANDN, BLSR and its two, BZHI and BEXTR write all six (those
        // they do not set they clear); the shifts, MULX and RORX leave them.
        0x4f2 | 0x4f3 | 0x4f5 => Flags::All,
        0x4f7 if ins.pre == 0 => Flags::All,
        0x01..=0x3b | 0x81 | 0x83 | 0x85 | 0x1b8 | 0x1bc | 0x1bd | 0x69 | 0x6b | 0x1af | 0x1b1 => Flags::All,
        // TEST, NEG, MUL and IMUL write them; NOT, DIV and IDIV leave them.
        0xf7 if matches!(field, 0 | 3 | 4 | 5) => Flags::All,
        // A shift by a constant that is not zero; by CL it may be by nothing.
        0xc1 if field >= 4 && ins.imm as u32 & (if ins.size == 64 { 63 } else { 31 }) != 0 => Flags::All,
        0xd1 if field >= 4 => Flags::All,
        // (SHLD and SHRD write all six, but are not said to here: one in a block writes no
        // record of them, being there only where they are dead, and one that is
        // not there is not in the block for an instruction before it to count on.
        // It is as the rotations are: R123.)
        0x70..=0x7f | 0x180..=0x18f | 0xc3 | 0xe8 | 0xe9 | 0xeb | 0xff => Flags::Read,
        // CMOVcc and SETcc read them and go on.
        0x140..=0x14f | 0x190..=0x19f => Flags::Read,
        _ => Flags::Kept,
    }
}

/// What of the host's flags an instruction that writes all of x86's leaves behind for
/// a conditional jump to use.
fn host_flags_of(ins: &Ins) -> Option<HostFlags> {
    let field = ins.reg & 7;
    match ins.op {
        0x01 | 0x03 | 0x11 | 0x13 => Some(HostFlags::Add),
        0x19 | 0x1b | 0x29 | 0x2b | 0x39 | 0x3b | 0x1b1 => Some(HostFlags::Sub),
        0x09 | 0x0b | 0x21 | 0x23 | 0x31 | 0x33 | 0x85 => Some(HostFlags::Logic),
        0x81 | 0x83 => Some(match field {
            7 if ins.size < 32 && compares_wide(ins.imm) => HostFlags::SubWide,
            0 | 2 => HostFlags::Add,
            3 | 5 | 7 => HostFlags::Sub,
            _ => HostFlags::Logic,
        }),
        0xf7 if field == 0 => Some(HostFlags::Logic),
        0xf7 if field == 3 => Some(HostFlags::Sub),
        0xf7 if field == 4 && ins.size >= 32 => Some(HostFlags::HighHalf),
        // A shift of 32 or 64 bits by a constant that is not zero (R075).
        0xc1 | 0xd1 if field >= 4 && ins.size >= 32 && (ins.op == 0xd1 || ins.imm as u32 & (ins.size - 1) != 0) => Some(HostFlags::ZeroSign),
        // BMI (R247). ANDN's flags are a logical operation's but for the parity,
        // which no jump is answered on; of BLSR and its two and of BZHI, zero and
        // sign are the result's and the carry is not the host's.
        0x4f2 => Some(HostFlags::Logic),
        0x4f3 | 0x4f5 => Some(HostFlags::ZeroSign),
        0xff if field < 2 => Some(HostFlags::IncDec),
        0x12e | 0x12f => Some(HostFlags::Float),
        _ => None,
    }
}

/// Whether a CMP of 8 or 16 bits with this constant is the host's CMP or CMN of the
/// operand with its sign carried up (R210): what those carry.
fn compares_wide(imm: i64) -> bool {
    (-4095..4096).contains(&imm)
}

/// A record of the flags that is not written by its instruction but, if at all, by the
/// jump that follows it at once, on the ways where the flags are not dead (R014).
#[derive(Clone, Copy)]
struct Later {
    kind: u64,
    bits: u32,
    /// The register that holds the first operand, or the result.
    a: u8,
    b: Second,
}

#[derive(Clone, Copy)]
enum Second {
    None,
    Reg(u8),
    Imm(u64),
    /// TEST: the record is the AND of `a` and this register, or this constant.
    AndReg(u8),
    AndImm(u64),
}

/// What an instruction's record needs, if all of it is still in the guest's registers
/// when the instruction is done: an arithmetic or logic instruction of 32 or 64 bits
/// on a register with a register or a constant. Not where the two operands are one
/// register and the result has taken its place.
fn later_of(ins: &Ins) -> Option<Later> {
    let field = ins.reg & 7;
    // Of 8 and 16 bits (R210): CMP and TEST alone, of registers whose low bits the
    // operand is (not AH and its like).
    if ins.size < 32 {
        let high = |r: u8| ins.size == 8 && !ins.rex && (4..8).contains(&r);
        let ok = match (ins.op, ins.rm) {
            (0x39 | 0x85, Rm::Reg(d)) | (0x3b, Rm::Reg(d)) => !high(d) && !high(ins.reg),
            (0x81 | 0x83, Rm::Reg(d)) => field == 7 && !high(d),
            (0xf7, Rm::Reg(d)) => field == 0 && !high(d),
            _ => false,
        };
        if !ok {
            return None;
        }
    }
    // (the kind among the opcodes 00h to 3Fh, the register written or compared, the
    // other operand)
    let (kind, a, b) = match (ins.op, ins.rm) {
        (0x01 | 0x09 | 0x21 | 0x29 | 0x31 | 0x39, Rm::Reg(d)) => ((ins.op >> 3) as u8, d, Second::Reg(ins.reg)),
        (0x03 | 0x0b | 0x23 | 0x2b | 0x33 | 0x3b, Rm::Reg(s)) => ((ins.op >> 3) as u8, ins.reg, Second::Reg(s)),
        (0x85, Rm::Reg(d)) => (8, d, Second::Reg(ins.reg)),
        (0x81 | 0x83, Rm::Reg(d)) => (field, d, Second::Imm(ins.imm as u64)),
        (0xf7, Rm::Reg(d)) if field == 0 => (8, d, Second::Imm(ins.imm as u64)),
        _ => return None,
    };
    let same = matches!(b, Second::Reg(r) if r == a);
    let (kind, b) = match (kind, b) {
        (0, _) if !same => (REC_ADD_BY_RESULT, b),
        // (A register less itself is nothing less nothing by its flags too, so this
        // one would come out right; it is refused with the addition for plainness.)
        (5, _) if !same => (REC_SUB_BY_RESULT, b),
        (7, _) => (REC_SUB, b),
        (1 | 4 | 6, _) => (REC_LOGIC, Second::None),
        (8, Second::Reg(r)) => (REC_LOGIC, Second::AndReg(r)),
        (8, Second::Imm(v)) => (REC_LOGIC, Second::AndImm(v)),
        _ => return None,
    };
    Some(Later { kind, bits: ins.size, a, b })
}

/// Does a block go on past a conditional jump that the host's flags answer? Where
/// blocks do at all, the jump is not to the block's own start (that is a loop, whose
/// jump goes there itself and ends the block), and the block has room for an
/// instruction more.
fn goes_on(blocks_do: bool, block: u64, target: u64, room: usize) -> bool {
    blocks_do && target != block && room > 0
}

/// The reading on from an instruction that sets the flags, to find whether anything
/// can read them before they are written whole again.
struct Scan<'a, 'b> {
    m: &'a Mem,
    /// How many instructions more may be read before giving up.
    budget: usize,
    /// The lowest and one past the highest address read.
    span: (u64, u64),
    /// Each instruction read, from and to, noted where a cache of translations is in
    /// use (R084): with none, nothing is noted, and nothing is allocated (R086).
    reads: Option<&'b mut Vec<(u64, u64)>>,
    /// What has been read before (R310).
    memo: &'b mut Read,
    /// A conditional jump of the block was passed that the host's flags answer: the
    /// flags are dead as a record, but the host's are asked for.
    asked: bool,
    /// Where the block the question is asked for begins, and whether its blocks go
    /// on past a conditional jump (R018): the translator's own rule for which jumps
    /// end a block, which this reading must have the same.
    block: u64,
    goes_on: bool,
    /// The flags must be written whole inside the block itself: where each block is
    /// compared with the interpreter at its end (`--jit-check`), flags that are dead
    /// only by what a later block does are still compared. (Found by busybox's MD5,
    /// R026: a rotation was the 64th instruction of a block, and the addition that
    /// writes its flags over the first of the next.)
    within: bool,
}

impl Scan<'_, '_> {
    /// Are the flags dead from `at` on: written whole on every way before anything
    /// reads them? `host` is what the host's flags can say for a conditional jump, and
    /// `room` how many instructions more the block the question is asked for may hold:
    /// a conditional jump inside that block which the host's flags answer does not
    /// read the record, and both its ways are followed. Anything not known, a return,
    /// a jump through an operand, or the budget run out: not dead.
    fn dead(&mut self, mut at: u64, mut host: Option<HostFlags>, mut room: usize, depth: u32) -> bool {
        loop {
            if self.budget == 0 {
                return false;
            }
            self.budget -= 1;
            let Some(ins) = self.memo.once(self.m, at) else {
                return false;
            };
            let next = at.wrapping_add(ins.len as u64);
            self.span = (self.span.0.min(at), self.span.1.max(next));
            if let Some(reads) = self.reads.as_deref_mut() {
                reads.push((at, next));
            }
            let inside = room > 0;
            if self.within && !inside {
                return false;
            }
            room = room.saturating_sub(1);
            match flags_of(&ins) {
                Flags::All => return true,
                // In the block, with the host's flags saying what the carry is, it
                // reads no record; and after it the flags are its own.
                Flags::Carry => {
                    if !(inside && host.and_then(|h| condition(2, h)).is_some()) {
                        return false;
                    }
                    self.asked = true;
                    // (R276.) With an operand in memory it may fault, and is then
                    // the interpreter's to make again, after a handler it may be:
                    // the carry it reads is to be in the record. (The host's flags
                    // answer it in the block all the same.)
                    return !matches!(ins.rm, Rm::Mem { .. });
                }
                Flags::Kept => {
                    // A shift by CL or a rotation leaves the host's flags no longer
                    // what a jump would ask (and a rotation may end the block); so
                    // does a division, which tests its operands with them.
                    // And a repeated move or store may leave the block for the
                    // interpreter (too many, or going down: R054), which then runs
                    // what follows with the record: a jump after it is not taken
                    // to be answered by the host's flags, though in the block it
                    // is. (Found by uvicorn's start: a comparison, a long REP MOVSB,
                    // and the jump on the comparison.)
                    if matches!(ins.op, 0xc1 | 0xd1 | 0xd3 | 0x1a4 | 0x1ac | 0xf7 | 0x1a3 | 0x1ab | 0x1b3 | 0x1bb | 0x1ba | 0xa5 | 0xab) || sse_spends_flags(ins.op, ins.imm) {
                        host = None;
                    }
                    // And so may any instruction that reads or writes memory: a store
                    // the host refuses because the page holds translated code is
                    // made by the interpreter, which goes on from it (R100: HotSpot's
                    // `ciEnv::register_method` compares, stores twice into the code
                    // cache, and jumps on the comparison; with the comparison's
                    // record not written the jump read the record before it, and a
                    // method compiled for a running loop was made the method's
                    // ordinary code: R085). A fault of the guest's own leaves the
                    // block the same way, and its handler is given the flags.
                    if matches!(ins.rm, Rm::Mem { .. }) && ins.op != 0x8d {
                        host = None;
                    }
                    at = next;
                }
                Flags::Read => match ins.op {
                    // CMOVcc and SETcc: in the block and answered by the host's flags
                    // they read no record, and the flags are as they were after them.
                    0x140..=0x14f | 0x190..=0x19f => {
                        if !(inside && host.and_then(|h| condition(ins.op as u8 & 15, h)).is_some()) {
                            return false;
                        }
                        self.asked = true;
                        // (R276: as the readers of the carry.)
                        if matches!(ins.rm, Rm::Mem { .. }) {
                            return false;
                        }
                        at = next;
                    }
                    0x70..=0x7f | 0x180..=0x18f => {
                        // In the block and answered by the host's flags, it reads no
                        // record. Past it the host's flags are someone else's.
                        let answered = inside && host.and_then(|h| condition(ins.op as u8 & 15, h)).is_some();
                        if !answered || depth == 0 {
                            return false;
                        }
                        self.asked = true;
                        // The way taken is another block's from here.
                        if !self.dead(ins.imm as u64, None, 0, depth - 1) {
                            return false;
                        }
                        // The way not taken is this block's still, with the host's
                        // flags as they are, if the block goes on past the jump.
                        if goes_on(self.goes_on, self.block, ins.imm as u64, room) {
                            at = next;
                        } else {
                            return self.dead(next, None, 0, depth - 1);
                        }
                    }
                    // A jump or a call to a constant: on from there, in another block.
                    0xe8 | 0xe9 | 0xeb => {
                        at = ins.imm as u64;
                        host = None;
                        room = 0;
                    }
                    _ => return false,
                },
            }
        }
    }
}

/// The way taken of a conditional jump that its block goes on past: written after the
/// block's end.
struct Taken {
    /// Where the jump is in the block's code, to be given its distance.
    jump: usize,
    cond: Cond,
    /// Where it goes in the guest, and how many of the block's instructions were run
    /// when it is taken.
    target: u64,
    n: usize,
    /// The record that was left for the jump, if this way needs it.
    later: Option<Later>,
}

/// What kind of instruction last set the host's flags, so that a conditional jump
/// after it can use them as they are.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HostFlags {
    /// Of an ADDS: the host's carry is x86's.
    Add,
    /// Of a SUBS: the host's carry is x86's turned over.
    Sub,
    /// Of a SUBS of operands of 8 or 16 bits with their signs carried up to 32
    /// (R210): zero, the carry (turned over) and "less" are x86's; the sign and
    /// the overflow by themselves are not.
    SubWide,
    /// Of an ANDS: carry and overflow are clear, as x86's are.
    Logic,
    /// Of an ADDS or SUBS of one for INC or DEC: zero, sign and overflow are x86's;
    /// the carry is not (x86's is the one from before, and is in the record).
    IncDec,
    /// Of a bit test: the host's carry is clear where x86's is set, as after a SUBS,
    /// and nothing else of x86's flags is in the host's (a bit test leaves them).
    Bit,
    /// Of a comparison of two floats, with "either is not a number" made 0111 (N Z C
    /// V): then each of x86's conditions on ZF, PF and CF is one of the host's
    /// (ADR 0015, point 4; the table there has two branches for equality, which the
    /// 0111 saves).
    Float,
    /// Of an ANDS of a shift's result with itself (R075): zero and sign are x86's,
    /// and nothing else is (a shift's carry and overflow are not the host's).
    ZeroSign,
    /// Of a SUBS of the upper half of MUL's product less nothing (R075): x86's CF
    /// and OF are both "it is not zero", which is the host's Z turned over.
    HighHalf,
}

/// How one of x86's sixteen conditions is asked of the host's flags.
enum Jump {
    If(Cond),
    Always,
    Never,
}

fn condition(cc: u8, flags: HostFlags) -> Option<Jump> {
    use Cond::*;
    use HostFlags::*;
    // By pairs: the odd one of each is the even one's opposite.
    let even = match (cc >> 1, flags) {
        (2, ZeroSign) => Jump::If(Eq),
        (4, ZeroSign) => Jump::If(Mi),
        (_, ZeroSign) => return None,
        (0 | 1, HighHalf) => Jump::If(Ne),
        (_, HighHalf) => return None,
        (1, Bit) => Jump::If(Lo),
        (_, Bit) => return None,
        // After a comparison of floats OF and SF are clear, CF is "less or not
        // numbers", ZF "equal or not numbers", PF "not numbers".
        (0 | 4 | 6, Float) => Jump::Never,
        (1, Float) => Jump::If(Lt),
        (2 | 7, Float) => Jump::If(Eq),
        (3, Float) => Jump::If(Le),
        (5, Float) => Jump::If(Vs),
        // After INC and DEC the host's carry is not x86's, which they keep.
        (1 | 3, IncDec) => return None,
        // The difference of two signs carried up does not overflow.
        (0 | 4, SubWide) => return None,
        (0, _) => Jump::If(Vs),                     // overflow
        (1, Sub | SubWide) => Jump::If(Lo),         // below: carry
        (1, Add) => Jump::If(Hs),
        (1, Logic) => Jump::Never,
        (2, _) => Jump::If(Eq),                     // equal
        (3, Sub | SubWide) => Jump::If(Ls),         // below or equal: carry or zero
        (3, Add) => return None,
        (3, Logic) => Jump::If(Eq),
        (4, _) => Jump::If(Mi),                     // sign
        (5, _) => return None,                      // parity: the host has none
        (6, _) => Jump::If(Lt),                     // less: sign is not overflow
        _ => Jump::If(Le),                          // less or equal
    };
    Some(match (even, cc & 1 != 0) {
        (j, false) => j,
        (Jump::If(c), true) => Jump::If(c.not()),
        (Jump::Always, true) => Jump::Never,
        (Jump::Never, true) => Jump::Always,
    })
}

/// A chain of scalar operations on one register, with one check for them all
/// (R295; `Emit::chain` says what is one).
struct Chain {
    /// The load it begins with and the operations after it, with where each is.
    ops: Vec<(u64, Ins)>,
    /// The instructions of general registers that stand between, which are
    /// translated after the check: where each is.
    put_off: Vec<u64>,
    /// Where the instruction after the chain is.
    end: u64,
}

/// A run is made where the instructions it spares are this many halves of those it
/// adds, or more (R301).
const RUN_PAYS: u32 = 3;

/// What the packed arithmetic of a run has made and nothing has looked at (R301):
/// for each vector register nothing, or whether it is of doubles, whether of 256
/// bits, and whether what is not a number in it is in another of these too.
type Owed = [Option<(bool, bool, bool)>; 16];

/// The run being translated (R301).
struct Running {
    run: Run,
    /// What is to be looked at after it.
    owed: Owed,
    /// How many ways out to the interpreter the block had before it.
    bails: usize,
    /// For each of its instructions, the registers whose upper halves it may read
    /// and those whose it writes.
    uppers: Vec<(u16, u16)>,
    /// The upper halves the run has written, which the CPU's record does not have
    /// yet; and those of them that are in the place aside (`Cpu::aside`), from
    /// where they come back if no register keeps them.
    owing: u16,
    spilled: u16,
}

/// The registers whose upper halves an instruction of a run may read.
fn run_reads(ins: &Ins) -> u16 {
    let rm = match ins.rm {
        Rm::Reg(s) => 1u16 << s,
        Rm::Mem { .. } => 0,
    };
    // Those without a first source.
    let one = matches!(ins.op, 0x110 | 0x128 | 0x16f | 0x112 | 0x116 | 0x301 | 0x304 | 0x305 | 0x151 | 0x170 | 0x118) || is_broadcast(ins.op) || matches!(ins.op, 0x218 | 0x219) || is_ymm_twice(ins.op);
    match (ins.long || ins.vex, one) {
        (false, _) => 0,
        (_, true) => rm,
        (_, false) if is_fma_packed(ins.op) => rm | 1 << ins.v | 1 << ins.reg,
        _ => rm | 1 << ins.v,
    }
}

/// Whether the instruction the CPU is at is an FMA of every element that multiplies
/// nothing and infinity (R301). With an addend that is not a number x86 says no
/// invalid operation of it and the host does (R234); with another both do.
pub fn multiplies_nothing_by_infinity(c: &Cpu, m: &Mem) -> bool {
    let (code, have) = m.code_at(c.rip);
    let Some(ins) = read(unsafe { std::slice::from_raw_parts(code, have) }, c.rip).filter(|ins| is_fma_packed(ins.op)) else { return false };
    let bytes = |i: u8| {
        let i = 2 * i as usize;
        [c.xmm[i], c.xmm[i + 1], c.ymm[i], c.ymm[i + 1]].map(u64::to_le_bytes).concat()
    };
    let len = if ins.long { 32 } else { 16 };
    let operand = match ins.rm {
        Rm::Reg(s) => bytes(s),
        Rm::Mem { base, index, disp } => {
            let seg = [0, c.fs_base, c.gs_base][ins.seg as usize];
            let at = seg.wrapping_add(base.map_or(0, |r| c.reg[r as usize])).wrapping_add(index.map_or(0, |(r, by)| c.reg[r as usize] << by)).wrapping_add(disp as u64);
            let mut b = vec![0; 32];
            if m.read_bytes(at, &mut b[..len]).is_err() {
                return false;
            }
            b
        }
    };
    let of = [bytes(ins.reg), bytes(ins.v), operand];
    let (x, y, _) = fma_operands(ins.op);
    let size = ins.size as usize / 8;
    (0..len).step_by(size).any(|at| {
        // (A single is the same question as a double.)
        let [x, y] = [x, y].map(|i: usize| {
            let b = &of[i][at..at + size];
            if size == 8 { f64::from_le_bytes(b.try_into().unwrap()) } else { f32::from_le_bytes(b.try_into().unwrap()) as f64 }
        });
        x == 0.0 && y.is_infinite() || x.is_infinite() && y == 0.0
    })
}

/// Which of an FMA's operands are multiplied and which is the addend: 0, 1 and 2,
/// the register written, vvvv's, the operand.
fn fma_operands(op: u16) -> (usize, usize, usize) {
    match op >> 4 & 0xf {
        9 => (0, 2, 1),
        0xa => (1, 0, 2),
        _ => (1, 2, 0),
    }
}

/// The packed arithmetic a run is made for: whether it is of doubles, and the
/// registers whose every element goes into an element of what it makes (bit i for
/// register i).
fn run_arithmetic(ins: &Ins) -> Option<(bool, u16)> {
    let rm = match ins.rm {
        Rm::Reg(s) => 1u16 << s,
        Rm::Mem { .. } => 0,
    };
    match ins.op {
        0x151 if ins.pre < 2 => Some((ins.pre == 1, rm)),
        0x158 | 0x159 | 0x15c | 0x15e if ins.pre < 2 => Some((ins.pre == 1, rm | 1 << ins.v)),
        // (The sums of neighbours too: every element goes into one.)
        0x1d0 | 0x17c if !ins.long => Some((ins.pre == 1, rm | 1 << ins.v)),
        op if is_fma_packed(op) => Some((ins.size == 64, rm | 1 << ins.v | 1 << ins.reg)),
        _ => None,
    }
}

/// What of general registers alone may stand in a run (R301): the registers it
/// writes, and whether it writes flags. Additions, copies and constants,
/// comparisons, and the choice by flags.
fn run_general(ins: &Ins) -> Option<(u16, bool)> {
    if let Some(to) = adds_to(ins.op, ins) {
        return Some((1 << to, ins.op != 0x8d));
    }
    let Rm::Reg(s) = ins.rm else { return None };
    match ins.op {
        _ if ins.size < 32 => None,
        0x89 | 0xc7 => Some((1 << s, false)),
        0x8b | 0x140..=0x14f => Some((1 << ins.reg, false)),
        0xb8..=0xbf => Some((1 << ins.reg, false)),
        0x39 | 0x3b | 0x85 => Some((0, true)),
        0x81 | 0x83 if ins.reg & 7 == 7 => Some((0, true)),
        0xf7 if ins.reg & 7 == 0 => Some((0, true)),
        _ => None,
    }
}

/// What else may stand in a run and writes the vector register in `reg`, all of it
/// anew, with nothing looked at: loads and copies, orders of elements, logic.
fn run_vector(ins: &Ins) -> bool {
    match ins.op {
        0x110 => ins.pre < 2 || matches!(ins.rm, Rm::Mem { .. }),
        0x128 | 0x16f | 0x114 | 0x115 | 0x154..=0x157 | 0x170 | 0x1c6 | 0x1ef => true,
        0x112 | 0x116 => ins.pre >= 2,
        0x301 | 0x304..=0x306 | 0x30c | 0x30d | 0x318 => true,
        op => is_broadcast(op) || matches!(op, 0x218 | 0x219) || is_ymm_twice(op),
    }
}

struct Emit<'a> {
    w: Vec<u32>,
    /// What has been read before (R310).
    memo: &'a mut Read,
    /// The instruction being translated is behind VEX: its operand in memory may be
    /// at any address (R123).
    vex: bool,
    /// The block has written the mark that the upper halves are in use, and no
    /// VZEROUPPER has come since (R245): it need not be written again. (A block is
    /// one run: what one instruction wrote is written before every later one. What
    /// else clears the mark is the interpreter's, which no block goes on past.)
    marked: bool,
    /// The upper halves of YMM registers that the block has loaded or stored and
    /// that are in a register of the host's since (R264): which of v20 to v31, by
    /// the YMM register's number; and which of the twelve is given next. The
    /// CPU's record is as true as ever: these are only read.
    kept: [Option<u8>; KEPT_FOR],
    /// The YMM register whose numbers of elements the two last of `kept` were made
    /// of (R299, `bytes_of_elements`).
    indexed: Option<u8>,
    keep_next: u8,
    /// The YMM registers (bit i for register i) whose upper halves this block has
    /// made nothing in the CPU's record and not written since (R290).
    nothing: u16,
    /// The vector registers known to hold numbers alone, by `numbers_in` (R297): an
    /// instruction before this one in the block made the register and found it so,
    /// and nothing has written it since. And what the instruction being translated
    /// makes so: the register and how much of it.
    numbers: [u8; 16],
    made: Option<(u8, u8)>,
    /// The kept registers this instruction reads or writes (bit i for v20 + i):
    /// none of them is taken for another upper half before the next instruction.
    held: u16,
    /// Loads and stores of the guest's memory are ordered as x86 orders them: the
    /// process has more than one thread.
    ordered: bool,
    /// The segment the memory operand of the instruction being translated is
    /// relative to (`Ins::seg`); nothing for LEA, which only works an address out.
    seg: u8,
    flags: Option<HostFlags>,
    m: &'a Mem,
    /// Where the block begins: what is read to prove flags dead is to lie near it.
    rip: u64,
    /// Every record is to be written (`--jit-check` compares the flags).
    exact: bool,
    /// The instruction being translated need not write its record: its flags are dead.
    skip: bool,
    /// What was read to decide that, for all the instructions so far.
    seen: Option<(u64, u64)>,
    read: Vec<(u64, u64)>,
    /// The record that the jump now to be translated writes on the ways that need it.
    later: Option<Later>,
    /// The instruction being translated must leave the host's flags as x86's would
    /// be: its record is written (something may read the flags), or a jump of the
    /// block will ask the host's.
    host: bool,
    /// The ways out to the interpreter that are written after the block's end: where
    /// the conditional jump to each is, the instruction it leaves to the interpreter,
    /// and how many of the block's instructions came before that one.
    bails: Vec<(usize, u64, usize)>,
    /// The checks whose jump goes to `mend` (R298).
    mends: Vec<Mend>,
    /// The instruction being translated: where it is, and how many of the block
    /// came before it (for a way out to the interpreter from inside it).
    now: (u64, usize),
    /// The run being translated (R301), and the block's runs before it.
    run: Option<Running>,
    runs: Vec<Run>,
    /// Where the instruction being translated begins in `w`.
    ins_start: usize,
    /// The checks of addresses (R143): where each one's jump is, and which of the
    /// block's instructions it is in.
    checks: Vec<(usize, usize)>,
    /// For each of the guest's general registers, where in `w` a check of an
    /// address that was it and a displacement within `NEAR` ended (R146).
    checked: [Option<usize>; 16],
    /// RSP may have been written since it was last known to be within the guest's
    /// memory (R208): it is checked before the block can go on to another.
    due: bool,
    /// Addresses are looked at before they are used (`strict`, ADR 0024).
    strict: bool,
    /// RSP's host register holds RSP itself, not the host's address (R214): only
    /// between the two instructions that take the base off and put it on again,
    /// around an instruction of registers alone that can leave by no way out.
    plain: bool,
    /// The host has refused an ordered access of the instruction being translated
    /// for its alignment (R271): its loads and stores are plain ones, a full
    /// barrier before a store (all before it is done first, as a store that
    /// releases has it) and after a load (nothing after it is done before it, as
    /// the ordered load has it). Only in an ordered block.
    refused: bool,
    /// The stretches of `w` that each as a whole add a constant to RSP (ADD and SUB
    /// of RSP and a constant, whose host's instructions may set the flags and take
    /// the constant from a register): where each begins and ends, and the constant.
    moves: Vec<(usize, usize, i64)>,
    /// What the last address worked out by `address` was made of, the register it
    /// is in, and where in `w` it was done.
    addr_from: Option<(Made, u8, usize)>,
    /// The landings of returns written so far (`Built::pads`).
    pads: Vec<(u32, u64)>,
    /// With `--jit-count`: the counters of the ways out before the block's last
    /// instruction, and how many instructions had run (R076).
    exits: Option<Vec<(u32, u32)>>,
    /// With `--jit-count`: where the words are that an ordinary going does not run
    /// (R217), to be taken off the lengths the count is made with.
    idle: Vec<usize>,
    /// The address of the instruction a way out is written for, where that is not
    /// the one being translated (a jump's way taken, written after the block).
    leaves: Option<u64>,
    /// Where the instruction of each lookup in the table that says its size is
    /// (`Built::lookups`).
    lookups: Vec<u32>,
    /// The ways out to a constant address written so far: where each one's branch is
    /// and the address. What hands the address to r64m is written after the block's
    /// end, out of the way of the code that runs (R072).
    outs: Vec<(usize, u64, bool)>,
}

impl Emit<'_> {
    /// Are the flags dead from `at` on (`Scan::dead`)? What is read to say so becomes
    /// part of what the block rests on, and must lie within a few pages of it.
    fn dead(&mut self, at: u64, host: Option<HostFlags>, room: usize) -> bool {
        // What the scan reads is noted straight into the block's own list, and taken
        // back off it if the answer is not used (R086).
        let noted = self.read.len();
        let reads = (super::cache::on() || cfg!(test)).then_some(&mut self.read);
        let mut scan = Scan { m: self.m, budget: 48, span: (at, at), reads, memo: &mut *self.memo, asked: false, block: self.rip, goes_on: !self.exact, within: self.exact };
        let dead = scan.dead(at, host, room, 2);
        let (asked, (lo, hi)) = (scan.asked, scan.span);
        if !dead {
            self.read.truncate(noted);
            return false;
        }
        self.host = asked;
        if lo < self.rip.saturating_sub(0x2000) || hi > self.rip.saturating_add(0x4000) {
            self.read.truncate(noted);
            return false;
        }
        self.seen = Some(match self.seen {
            Some((a, b)) => (a.min(lo), b.max(hi)),
            None => (lo, hi),
        });
        true
    }

    fn put(&mut self, word: u32) {
        self.w.push(word);
    }

    /// The jump to the way out. Its address is in x24 as the way in left it, but for
    /// blocks with ordered accesses, which use x24 for an address: those load it from
    /// the `Cpu`. (T1 is free wherever a block leaves. Loading it always cost a
    /// compilation with one thread 1 to 2 in a hundred, R034.)
    fn way_out(&mut self) {
        if self.ordered {
            self.put(a64::mem_imm(Size::X, Op::Load, T1, CPU, offset_of!(Cpu, way_out) as u32));
            self.put(a64::br(T1));
        } else {
            self.put(a64::br(HOST));
        }
    }

    /// A load from the guest's memory at the address in `at`, or a store to it: plain,
    /// or, where memory is shared between threads, ordered as x86 orders it (ADR
    /// 0019, point D): the host's address worked out, then the load that sees what
    /// was released or the store that releases. Either way one instruction touches
    /// the memory, and a fault is at it.
    fn mem(&mut self, size: Size, op: Op, rt: u8, at: u8) {
        self.held(at);
        if !self.ordered {
            return self.put(a64::mem_reg(size, op, rt, BASE, at));
        }
        if self.refused {
            let store = matches!(op, Op::Store);
            return self.between(store, a64::mem_reg(size, op, rt, BASE, at));
        }
        self.put(a64::arith(true, false, false, HOST, BASE, at, 0));
        match op {
            Op::Store => self.put(a64::stlr(size, rt, HOST)),
            Op::Load => self.put(a64::ldapr(size, rt, HOST)),
            Op::LoadSigned => {
                self.put(a64::ldapr(size, rt, HOST));
                self.put(a64::sxt(true, rt, rt, 8 << size as u32));
            }
        }
    }

    /// A plain access in an ordered block (see `refused`): the barrier before a
    /// store, after a load.
    fn between(&mut self, store: bool, access: u32) {
        if store {
            self.put(a64::DMB_ISH);
        }
        self.put(access);
        if !store {
            self.put(a64::DMB_ISH);
        }
    }

    /// The same for a vector register. Ordered, it goes by way of T4 (and T5 for the
    /// upper half of all 128 bits): the host's ordered accesses are of general
    /// registers. A register loaded is not changed before its last load.
    fn fmem(&mut self, size: FpSize, load: bool, rt: u8, at: u8) {
        self.held(at);
        if !self.ordered {
            return self.put(a64::fp_mem(size, load, rt, BASE, at));
        }
        if self.refused {
            return self.between(!load, a64::fp_mem(size, load, rt, BASE, at));
        }
        let part = if size == FpSize::S { Size::W } else { Size::X };
        let wide = size != FpSize::S;
        if !load {
            self.put(a64::fmov_from_fp(wide, T4, rt));
            if size == FpSize::Q {
                self.put(a64::high_to(T5, rt));
            }
        }
        self.put(a64::arith(true, false, false, HOST, BASE, at, 0));
        self.put(if load { a64::ldapr(part, T4, HOST) } else { a64::stlr(part, T4, HOST) });
        if size == FpSize::Q {
            self.put(a64::arith_imm(true, false, false, HOST, HOST, 8, false));
            self.put(if load { a64::ldapr(Size::X, T5, HOST) } else { a64::stlr(Size::X, T5, HOST) });
        }
        if load {
            self.put(a64::fmov_to_fp(wide, rt, T4));
            if size == FpSize::Q {
                self.put(a64::ins_high_from(rt, T5));
            }
        }
    }

    fn constant(&mut self, rd: u8, value: u64) {
        let mut out = [0; 4];
        let n = a64::mov_imm(rd, value, &mut out);
        self.w.extend(&out[..n]);
    }

    /// The register that holds a memory operand's address in the guest: one of the
    /// guest's own if the address is just that, else `T1`, made here.
    fn address(&mut self, base: Option<u8>, index: Option<(u8, u32)>, disp: i64) -> u8 {
        let at = self.address_in_segment(base, index, disp);
        self.addr_from = match (base, index) {
            _ if self.seg != 0 => None,
            (Some(r), None) if r < 16 => Some((Made::Reg(r, disp), at, self.w.len())),
            (None, None) => Some((Made::Const(disp as u64), at, self.w.len())),
            _ => None,
        };
        if self.seg == 0 {
            return at;
        }
        // Relative to FS or GS: the segment's base is added (the thread's own data
        // and the stack protector's word are found so).
        let base = if self.seg == 1 { offset_of!(Cpu, fs_base) } else { offset_of!(Cpu, gs_base) };
        self.put(a64::mem_imm(Size::X, Op::Load, T5, CPU, base as u32));
        self.put(a64::arith(true, false, false, T1, at, T5, 0));
        T1
    }

    fn address_in_segment(&mut self, base: Option<u8>, index: Option<(u8, u32)>, disp: i64) -> u8 {
        let mut at = base;
        // RSP's register holds the host's address (R214): the number, in T1.
        if base == Some(RSP) && !self.plain {
            self.stack_value(T1);
            at = Some(T1);
        }
        if let Some((i, scale)) = index {
            match at {
                Some(b) => self.put(a64::arith(true, false, false, T1, b, i, scale)),
                None if scale == 0 => {}
                None => self.put(a64::lsl(true, T1, i, scale)),
            }
            at = Some(if at.is_none() && scale == 0 { i } else { T1 });
        }
        let Some(at) = at else {
            self.constant(T1, disp as u64);
            return T1;
        };
        match disp {
            0 => return at,
            1..4096 => self.put(a64::arith_imm(true, false, false, T1, at, disp as u32, false)),
            -4095..0 => self.put(a64::arith_imm(true, true, false, T1, at, -disp as u32, false)),
            _ => {
                // (In T5: T0 may hold an operand brought down from AH or its like.)
                self.constant(T5, disp as u64);
                self.put(a64::arith(true, false, false, T1, at, T5, 0));
            }
        }
        T1
    }

    /// LEA into `to` (R263): the address as `address_in_segment` makes it, but its
    /// last sum is written straight into the register, at the register's width (the
    /// lower 32 bits of a sum are the sum of the lower 32 bits). What comes before
    /// the last is in T1, so `to` may be the base or the index.
    fn lea(&mut self, wide: bool, to: u8, base: Option<u8>, index: Option<(u8, u32)>, disp: i64) {
        let mut at = base;
        if base == Some(RSP) && !self.plain {
            self.stack_value(T1);
            at = Some(T1);
        }
        if let Some((i, scale)) = index {
            // The last, if no constant follows.
            let (w, d) = if disp == 0 { (wide, to) } else { (true, T1) };
            match at {
                Some(b) => self.put(a64::arith(w, false, false, d, b, i, scale)),
                None if scale == 0 => self.put(a64::mov(w, d, i)),
                None => self.put(a64::lsl(w, d, i, scale)),
            }
            if disp == 0 {
                return;
            }
            at = Some(T1);
        }
        match (at, disp) {
            (None, _) => self.constant(to, if wide { disp as u64 } else { disp as u32 as u64 }),
            (Some(a), 0) => self.put(a64::mov(wide, to, a)),
            (Some(a), 1..4096) => self.put(a64::arith_imm(wide, false, false, to, a, disp as u32, false)),
            (Some(a), -4095..0) => self.put(a64::arith_imm(wide, true, false, to, a, -disp as u32, false)),
            (Some(a), _) => {
                self.constant(T5, disp as u64);
                self.put(a64::arith(wide, false, false, to, a, T5, 0));
            }
        }
    }

    /// The record of the flags: the kind and the operands' width, the first operand
    /// (or the result), and the second if there is one.
    fn record(&mut self, kind: u64, bits: u32, a: u8, b: Option<u8>) {
        if self.skip {
            return;
        }
        self.put(a64::mov(true, REC_A, a));
        if let Some(b) = b {
            self.put(a64::mov(true, REC_B, b));
        }
        self.put(a64::movz(true, REC_KIND, (kind << 8 | bits as u64) as u16, 0));
    }

    /// Writes a record that was left for the jump to write.
    fn write_later(&mut self, l: Later) {
        match l.b {
            Second::None => self.put(a64::mov(true, REC_A, l.a)),
            Second::Reg(b) => {
                self.put(a64::mov(true, REC_A, l.a));
                self.put(a64::mov(true, REC_B, b));
            }
            Second::Imm(v) => {
                self.put(a64::mov(true, REC_A, l.a));
                self.constant(REC_B, v);
            }
            Second::AndReg(b) => self.put(a64::logic(true, Logic::And, REC_A, l.a, b)),
            Second::AndImm(v) => {
                self.constant(T3, v);
                self.put(a64::logic(true, Logic::And, REC_A, l.a, T3));
            }
        }
        self.put(a64::movz(true, REC_KIND, (l.kind << 8 | l.bits as u64) as u16, 0));
    }

    /// The host's flags made again from the record of the flags, for a conditional
    /// jump, CMOVcc or SETcc of condition `cc` that a block begins with (R203, R260).
    /// `record` is the record's first word as it was when the block was asked for: if
    /// it is an addition's, a subtraction's or a logical operation's (with nothing
    /// said of the carry beside), or a comparison of floats' (R273), or there is
    /// none (RFLAGS has the flags), the block
    /// supposes it is the same each time: where it is not, the instruction is the
    /// interpreter's, as it was before; where it is, the operation is done again on
    /// the record's operands, which are in their registers, or the host's flags are
    /// written from RFLAGS.
    fn again(&mut self, record: u64, cc: u8) {
        if record == 0 {
            // No record: sign, zero and overflow as RFLAGS has them, the carry turned
            // over, which is how a SUBS leaves the host's.
            if condition(cc, HostFlags::Sub).is_none() {
                return;
            }
            let (at, n) = self.now;
            self.put(a64::arith(true, true, true, a64::ZR, REC_KIND, a64::ZR, 0));
            self.bails.push((self.w.len(), at, n));
            self.put(a64::b_cond(Cond::Ne, 0));
            self.put(a64::mem_imm(Size::X, Op::Load, T4, CPU, offset_of!(Cpu, rflags) as u32));
            // CF is bit 0, ZF 6, SF 7, OF 11; the host's are N 31, Z 30, C 29, V 28.
            // What is left above bit 31 is not read.
            self.put(a64::mvn(true, T0, T4));
            self.put(a64::lsl(true, T0, T0, 29));
            self.put(a64::lsr(true, T4, T4, 6));
            self.put(a64::bfi(T0, T4, 30, 2));
            self.put(a64::lsr(true, T4, T4, 5));
            self.put(a64::bfi(T0, T4, 28, 1));
            self.put(a64::msr_nzcv(T0));
            self.flags = Some(HostFlags::Sub);
            return;
        }
        let (kind, bits) = (record >> 8, (record & 0xff) as u32);
        let host = match kind {
            REC_ADD | REC_ADD_BY_RESULT => HostFlags::Add,
            REC_SUB | REC_SUB_BY_RESULT => HostFlags::Sub,
            REC_LOGIC => HostFlags::Logic,
            // (R273.) Of two floats, singles or doubles, both of them numbers.
            REC_FLOAT if matches!(bits, 32 | 64) => HostFlags::Float,
            _ => return,
        };
        if !matches!(bits, 8 | 16 | 32 | 64) || condition(cc, host).is_none() {
            return;
        }
        let (at, n) = self.now;
        self.put(a64::movz(true, T0, record as u16, 0));
        self.put(a64::arith(true, true, true, a64::ZR, REC_KIND, T0, 0));
        self.bails.push((self.w.len(), at, n));
        self.put(a64::b_cond(Cond::Ne, 0));
        // Operands of 8 and 16 bits at the register's top, where the host's flags
        // of 32 bits are theirs (R197).
        let (wide, up) = (bits == 64, if bits < 32 { 32 - bits } else { 0 });
        match kind {
            // The result alone: an addition to nothing has its sign and zero, and
            // neither carry nor overflow.
            REC_LOGIC => self.put(a64::arith(wide, false, true, a64::ZR, a64::ZR, REC_A, up)),
            // The two compared again (R273), as UCOMIS compares them: 0111 where
            // either is not a number (R304). Of a signalling one the host says an
            // invalid operation a second time, and the comparison that wrote the
            // record has said it: nothing takes that back between, since the
            // record is a block's only, and LDMXCSR is the interpreter's, which
            // leaves none.
            REC_FLOAT => {
                self.put(a64::fmov_to_fp(wide, V0, REC_A));
                self.put(a64::fmov_to_fp(wide, V1, REC_B));
                self.put(a64::fcmp(wide, V0, V1));
                self.put(a64::fccmp(wide, V0, V1, 0b0111, Cond::Vc));
            }
            _ => {
                // The first operand: as it is, or had back from the result.
                let a = match kind {
                    REC_ADD_BY_RESULT => {
                        self.put(a64::arith(wide, true, false, T0, REC_A, REC_B, 0));
                        T0
                    }
                    REC_SUB_BY_RESULT => {
                        self.put(a64::arith(wide, false, false, T0, REC_A, REC_B, 0));
                        T0
                    }
                    _ => REC_A,
                };
                let a = if up == 0 {
                    a
                } else {
                    self.put(a64::lsl(false, T0, a, up));
                    T0
                };
                self.put(a64::arith(wide, host == HostFlags::Sub, true, a64::ZR, a, REC_B, up));
            }
        }
        self.flags = Some(host);
    }

    /// Must the record that was left for a conditional jump be written on its way to
    /// `rip`? Not if the flags are dead from there.
    fn way_needs(&mut self, rip: u64, later: Option<Later>) -> Option<Later> {
        later.filter(|_| !self.dead(rip, None, 0))
    }

    /// A way out of a conditional jump to `rip`, the block's instructions counted
    /// already: with the record that was left for the jump, if this way needs it.
    fn leave_way(&mut self, rip: u64, later: Option<Later>) {
        if let Some(l) = self.way_needs(rip, later) {
            self.write_later(l);
        }
        self.leave_counted(rip);
    }

    /// The record of an ADC or an SBB: its operands, and the carry that came in (in
    /// T4, as a number) above the kind.
    fn record_carry(&mut self, sub: bool, bits: u32, a: u8, b: u8) {
        if self.skip {
            return;
        }
        self.record(if sub { REC_SBB } else { REC_ADC }, bits, a, Some(b));
        self.put(a64::bfi(REC_KIND, T4, 16, 1));
    }

    /// The carry into T4 as a number, for an instruction that reads it where the
    /// host's flags do not say it. If the record says its carry was given (by INC, DEC
    /// or a bit test: the top of a loop whose carry came round through a DEC and a
    /// jump), that; if there is no record, RFLAGS has it; if the record is of an
    /// addition or a subtraction of 32 or 64 bits (a long run of code cut in two
    /// between an ADD and its ADC; a DEC after a compare in another block), the two
    /// added or compared again; of a logical operation, none (R319); with any
    /// other record the instruction is the interpreter's. Nothing of the instruction is done yet when this is asked. The
    /// host's flags are spent.
    fn given_carry(&mut self) {
        let given = REC_CARRY_GIVEN.trailing_zeros();
        self.put(a64::ubfx(T4, REC_KIND, given, 1));
        let to_given = self.w.len();
        self.put(a64::nop());
        let to_none = self.w.len();
        self.put(a64::nop());
        // (R319.) A record of a logical operation, of any width: no carry. What is
        // left of the record's first word with that kind taken off is the width.
        self.put(a64::arith_imm(true, true, false, T4, REC_KIND, (REC_LOGIC << 8) as u32, false));
        self.put(a64::arith_imm(true, true, true, a64::ZR, T4, 64, false));
        let not_logic = self.w.len();
        self.put(a64::b_cond(Cond::Hi, 0));
        self.put(a64::movz(false, T4, 0, 0));
        let over_logic = self.w.len();
        self.put(a64::nop());
        self.w[not_logic] = a64::b_cond(Cond::Hi, (self.w.len() - not_logic) as i32);
        // Of an addition or a subtraction, of 32 bits or 64: the two added or
        // compared again. (Of 64 bits since R043; the others since R319.) Each
        // jumps on to its own, and the last to the way out.
        let mut to = [0; 3];
        for (i, (kind, bits)) in [(REC_ADD, 64), (REC_ADD, 32), (REC_SUB, 64)].into_iter().enumerate() {
            self.put(a64::arith_imm(true, true, true, a64::ZR, REC_KIND, (kind << 8 | bits) as u32, false));
            to[i] = self.w.len();
            self.put(a64::b_cond(Cond::Eq, 0));
        }
        self.put(a64::arith_imm(true, true, true, a64::ZR, REC_KIND, (REC_SUB << 8 | 32) as u32, false));
        let j = self.w.len();
        self.put(a64::b_cond(Cond::Ne, 0));
        let (at, n) = self.now;
        self.bail(&[j], at, n);
        // A subtraction of 32 bits: a borrow where the first is below the second.
        self.put(a64::arith(false, true, true, a64::ZR, REC_A, REC_B, 0));
        self.put(a64::cset(false, T4, Cond::Lo));
        let mut overs = vec![over_logic, self.w.len()];
        self.put(a64::nop());
        for (i, (wide, sub)) in [(true, false), (false, false), (true, true)].into_iter().enumerate() {
            self.w[to[i]] = a64::b_cond(Cond::Eq, (self.w.len() - to[i]) as i32);
            self.put(a64::arith(wide, sub, true, a64::ZR, REC_A, REC_B, 0));
            self.put(a64::cset(false, T4, if sub { Cond::Lo } else { Cond::Hs }));
            overs.push(self.w.len());
            self.put(a64::nop());
        }
        self.w[to_none] = a64::cbz(true, false, REC_KIND, (self.w.len() - to_none) as i32);
        self.put(a64::mem_imm(Size::X, Op::Load, T4, CPU, offset_of!(Cpu, rflags) as u32));
        self.put(a64::ubfx(T4, T4, 0, 1));
        let over_two = self.w.len();
        self.put(a64::nop());
        self.w[to_given] = a64::cbz(true, true, T4, (self.w.len() - to_given) as i32);
        self.put(a64::ubfx(T4, REC_KIND, given + 1, 1));
        for over in overs.into_iter().chain([over_two]) {
            self.w[over] = a64::b((self.w.len() - over) as i32);
        }
    }

    /// The carry into T4 as a number: as the host's flags say it, or as the record
    /// does.
    fn carry_in(&mut self) {
        match self.flags.and_then(|f| condition(2, f)) {
            Some(Jump::If(cond)) => self.put(a64::cset(false, T4, cond)),
            Some(Jump::Always) => self.put(a64::movz(false, T4, 1, 0)),
            Some(Jump::Never) => self.put(a64::movz(false, T4, 0, 0)),
            None => self.given_carry(),
        }
    }

    /// The host's address of a memory operand, in T1: for the host's instructions
    /// that take an address in one register (its atomics).
    fn host_address(&mut self, rm: Rm) {
        let Rm::Mem { base, index, disp } = rm else { unreachable!("an operand in memory") };
        let at = self.address(base, index, disp);
        self.held(at);
        self.put(a64::arith(true, false, false, T1, BASE, at, 0));
    }

    /// The instruction being translated is the interpreter's if the address in `at`
    /// is not within the guest's memory (R143): the host's address is the base and
    /// the guest's address added, and one past the memory's end reached the host's
    /// own (Arm's Linux ignores an address's top byte, so one that is not canonical
    /// reached a page of the guest's that its low bits name). The interpreter has
    /// x86's answer. By T5, as `at_a_multiple`; the host's flags are not touched.
    /// (An access that begins in the memory and runs past its end faults in its last
    /// page, which is never mapped.)
    ///
    /// Not where it need not be (R146): an address that is a constant within the
    /// memory, or a register checked in an earlier instruction of the block and not
    /// written since and a displacement within `NEAR`, which is within `2 * NEAR` of
    /// the memory if it is outside it, where nothing is ever mapped (`mem::GUARD`):
    /// there the host faults, and the interpreter has the instruction as here.
    fn held(&mut self, at: u8) {
        debug_assert!(at != RSP || self.plain, "RSP's register is not the guest's address");
        if !self.strict {
            return;
        }
        let made = if at < 16 {
            Some(Made::Reg(at, 0))
        } else {
            self.addr_from.filter(|&(_, reg, word)| reg == at && !self.written_since(word, at)).map(|f| f.0)
        };
        let near = match made {
            Some(Made::Const(c)) if c < self.m.size() - PAGE => return,
            Some(Made::Reg(r, disp)) if disp.unsigned_abs() <= NEAR => Some((r, disp)),
            _ => None,
        };
        // (Moved since only by constants, which count against `NEAR` too: R148.)
        if let Some((r, disp)) = near
            && let Some(word) = self.checked[r as usize].filter(|&word| word <= self.ins_start)
            && self.moved_since(word, r).is_some_and(|moved| (disp + moved).unsigned_abs() <= NEAR)
        {
            return;
        }
        let near = near.map(|(r, _)| r);
        let bits = self.m.size().trailing_zeros();
        self.put(a64::ubfx(T5, at, bits, 64 - bits));
        self.checks.push((self.w.len(), self.now.1));
        self.put(a64::cbz(true, true, T5, 0));
        // The register the address was made of is checked from here, if it has not
        // been written since the address was made of it.
        if let Some(r) = near
            && (at == r || self.addr_from.is_some_and(|(_, _, word)| !self.written_since(word, r)))
        {
            self.checked[r as usize] = Some(self.w.len());
        }
    }

    /// RSP held to the guest's memory, if it is due (R208), before the instruction at
    /// `at`, the block's `n`th: outside it, the block is left there for the
    /// interpreter, as by any way out from inside.
    fn settle(&mut self, at: u64, n: usize) {
        if !self.due || !self.strict {
            self.due = false;
            return;
        }
        let bits = self.m.size().trailing_zeros();
        self.stack_value(T5);
        self.put(a64::ubfx(T5, T5, bits, 64 - bits));
        self.bails.push((self.w.len(), at, n));
        self.put(a64::cbz(true, true, T5, 0));
        self.due = false;
        self.checked[RSP as usize] = Some(self.w.len());
    }

    /// What the host's instructions written from `word` on add to register `r`, if
    /// none writes it otherwise than by adding or taking away a constant (R148).
    fn moved_since(&self, word: usize, r: u8) -> Option<i64> {
        let mut moved = 0i64;
        let mut i = word.min(self.w.len());
        while i < self.w.len() {
            // (An instruction of the guest's known to add a constant to RSP, R208.)
            if r == RSP
                && let Some(&(_, end, by)) = self.moves.iter().find(|&&(start, _, _)| start == i)
            {
                moved += by;
                i = end;
                continue;
            }
            let w = self.w[i];
            i += 1;
            if may_write(w) >> r & 1 == 0 {
                continue;
            }
            moved += moved_by(w, r)?;
        }
        Some(moved)
    }

    /// Whether a host instruction written from `word` on may write register `r`.
    fn written_since(&self, word: usize, r: u8) -> bool {
        self.w[word.min(self.w.len())..].iter().any(|&w| may_write(w) >> r & 1 != 0)
    }

    /// The instruction at `at`, the `n`th of the block, begins (R146): a register
    /// checked in the one before is checked no more if that one's code has a jump
    /// within itself, where a check may not have been run.
    fn begin(&mut self, at: u64, n: usize) {
        let (start, end) = (self.ins_start, self.w.len());
        if n > 0 && self.w[start..end].iter().enumerate().any(|(i, &w)| jumps_within(w, start + i, start, end)) {
            for c in &mut self.checked {
                if c.is_some_and(|word| word > start) {
                    *c = None;
                }
            }
        }
        self.still_numbers(start, end);
        self.now = (at, n);
        self.ins_start = end;
    }

    /// What is known of the vector registers (`numbers`, and `indexed`) after the
    /// host's instructions from `start` to `end` (R297): nothing of those they may
    /// write, but what the guest's instruction they are of has made.
    fn still_numbers(&mut self, start: usize, end: usize) {
        let made = self.made.take();
        if made.is_none() && self.numbers == [0; 16] && self.indexed.is_none() {
            return;
        }
        let written = self.w[start..end].iter().fold(0, |a, &w| a | may_write_vector(w));
        self.indexed = self.indexed.filter(|&v| written >> v & 1 == 0);
        for (i, n) in self.numbers.iter_mut().enumerate() {
            if written >> i & 1 == 1 {
                *n &= !(numbers_in(true, false) | numbers_in(false, false));
            }
        }
        if let Some((reg, what)) = made {
            self.numbers[reg as usize] |= what;
        }
    }

    /// Nothing is checked from here (a loop of the host's within an instruction).
    fn forget_checked(&mut self) {
        self.checked = [None; 16];
    }

    /// CMPXCHG of memory and a register (R054), with LOCK or without: the host's
    /// compare-and-swap, one act. What memory held is compared with the A register,
    /// which is given it if they differ; the flags are the comparison's. A fault is
    /// at the one host instruction that touches memory, with nothing changed.
    fn compare_and_swap(&mut self, wide: bool, src: u8, dst: Rm) {
        self.host_address(dst);
        self.put(a64::mov(true, T2, 0));
        self.put(a64::casal(wide, T2, src, T1));
        self.record(REC_SUB, if wide { 64 } else { 32 }, 0, Some(T2));
        self.put(a64::arith(wide, true, true, a64::ZR, 0, T2, 0));
        // (Of 32 bits what memory held has nothing above them; the register is
        // left whole where they were equal, as x86 leaves it.)
        self.put(a64::csel(true, 0, 0, T2, Cond::Eq));
        self.flags = Some(HostFlags::Sub);
    }

    /// XCHG of memory and a register (R054): the host's swap, one act, as x86's is
    /// with or without LOCK. The flags are left.
    /// XCHG of two registers (R204): three moves. Of one register and itself,
    /// nothing, but that 32 bits lose the upper half.
    fn exchange(&mut self, wide: bool, a: u8, b: u8) {
        if a == b {
            if !wide {
                self.put(a64::mov(false, a, a));
            }
            return;
        }
        self.put(a64::mov(wide, T0, a));
        self.put(a64::mov(wide, a, b));
        self.put(a64::mov(wide, b, T0));
    }

    fn swap(&mut self, wide: bool, reg: u8, dst: Rm) {
        self.host_address(dst);
        self.put(a64::swpal(wide, reg, T2, T1));
        self.put(a64::mov(wide, reg, T2));
    }

    /// REP MOVS or REP STOS of `bits` (R054), going up, of fewer than `MOST_REPEATS`
    /// elements: a loop of the host's. With the direction flag set, more to do, or
    /// begun already by the interpreter, it is the interpreter's, which does a long one at once as the host's own
    /// copy. Each element is done whole before the registers say so, and the
    /// count of instructions run goes on by one for each repetition after the
    /// first, as the interpreter counts them: a fault part of the way leaves all as
    /// x86 would. The host's flags are not touched.
    fn repeat(&mut self, moves: bool, bits: u32, at: u64, n: usize) {
        const RSI: u8 = 6;
        const RDI: u8 = 7;
        let direction = offset_of!(Cpu, rflags) as u32;
        self.put(a64::mem_imm(Size::X, Op::Load, T0, CPU, direction));
        self.put(a64::ubfx(T4, T0, 10, 1));
        let down = self.w.len();
        self.put(a64::cbz(true, true, T4, 0));
        // (RF: the interpreter began this very instruction and was left part of
        // the way, which it marks so; it clears the mark when it has done the rest.)
        self.put(a64::ubfx(T4, T0, 16, 1));
        let begun = self.w.len();
        self.put(a64::cbz(true, true, T4, 0));
        self.put(a64::lsr(true, T0, RCX, MOST_REPEATS.trailing_zeros()));
        let many = self.w.len();
        self.put(a64::cbz(true, true, T0, 0));
        self.bail(&[down, begun, many], at, n);
        let none = self.w.len();
        self.put(a64::nop());
        // The registers go round: none is checked within the loop (R146).
        self.forget_checked();
        let top = self.w.len();
        let element = size(bits);
        let from = if moves {
            self.mem(element, Op::Load, T2, RSI);
            T2
        } else {
            0
        };
        self.mem(element, Op::Store, from, RDI);
        if moves {
            self.put(a64::arith_imm(true, false, false, RSI, RSI, bits / 8, false));
        }
        self.put(a64::arith_imm(true, false, false, RDI, RDI, bits / 8, false));
        self.put(a64::arith_imm(true, true, false, RCX, RCX, 1, false));
        let last = self.w.len();
        self.put(a64::nop());
        self.ran(1);
        self.put(a64::b(top as i32 - self.w.len() as i32));
        for from in [none, last] {
            self.w[from] = a64::cbz(true, false, RCX, (self.w.len() - from) as i32);
        }
    }

    /// MOVS or STOS of `bits` with no count (R323), going up: one turn of `repeat`'s
    /// loop. With the direction flag set it is the interpreter's. The element is
    /// done whole before the registers say so: a fault leaves all as x86 would.
    /// The host's flags are not touched.
    fn once(&mut self, moves: bool, bits: u32, at: u64, n: usize) {
        const RSI: u8 = 6;
        const RDI: u8 = 7;
        self.put(a64::mem_imm(Size::X, Op::Load, T0, CPU, offset_of!(Cpu, rflags) as u32));
        self.put(a64::ubfx(T4, T0, 10, 1));
        let down = self.w.len();
        self.put(a64::cbz(true, true, T4, 0));
        self.bail(&[down], at, n);
        let element = size(bits);
        let from = if moves {
            self.mem(element, Op::Load, T2, RSI);
            T2
        } else {
            0
        };
        self.mem(element, Op::Store, from, RDI);
        // The registers are others now: neither is checked after (R146).
        self.forget_checked();
        if moves {
            self.put(a64::arith_imm(true, false, false, RSI, RSI, bits / 8, false));
        }
        self.put(a64::arith_imm(true, false, false, RDI, RDI, bits / 8, false));
    }

    /// INC or DEC of `dst`: an addition or a subtraction of one whose record says
    /// that the carry is not its own but the one given (R043).
    fn inc_dec(&mut self, sub: bool, bits: u32, dst: Rm) {
        let wide = bits == 64;
        let (a, to, at) = match dst {
            Rm::Reg(d) => (d, d, None),
            Rm::Mem { base, index, disp } => {
                let at = self.place(base, index, disp, size(bits) as u32);
                self.mem_at(size(bits), Op::Load, T2, at);
                (T2, T0, Some(at))
            }
        };
        if self.skip {
            // No record is wanted: the flags are dead after it, or a jump the
            // host's flags answer reads them and they are dead after that.
            self.put(a64::arith_imm(wide, sub, true, to, a, 1, false));
            if let Some(at) = at {
                self.mem_at(size(bits), Op::Store, to, at);
            }
            self.flags = Some(HostFlags::IncDec);
            return;
        }
        self.carry_in();
        self.put(a64::movz(true, T3, 1, 0));
        let kind = if sub { REC_SUB } else { REC_ADD };
        if at.is_none() {
            self.record(kind, bits, a, Some(T3));
        }
        self.put(a64::arith_imm(wide, sub, true, to, a, 1, false));
        if let Some(at) = at {
            self.mem_at(size(bits), Op::Store, to, at);
            self.record(kind, bits, T2, Some(T3));
        }
        let given = REC_CARRY_GIVEN.trailing_zeros();
        self.put(a64::bfi(REC_KIND, T3, given, 1));
        self.put(a64::bfi(REC_KIND, T4, given + 1, 1));
        self.flags = Some(HostFlags::IncDec);
    }

    /// A way out to the interpreter at `at`, the instruction now being translated,
    /// for the cases of it that are not done here (a division that would fault). `n`
    /// is how many instructions of the block came before it. Gives back where the
    /// jumps to it are to be written from: each is a place holding the condition's
    /// instruction with a distance of zero.
    fn bail(&mut self, jumps: &[usize], at: u64, n: usize) {
        // Over the way out, for the case that is done here.
        let over = self.w.len();
        self.put(a64::nop());
        let stub = self.w.len();
        for &j in jumps {
            // The distance goes into bits 5 to 23 of a CBZ, CBNZ or B.cond.
            self.w[j] |= ((stub - j) as u32 & 0x7_ffff) << 5;
        }
        self.bail_out(at, n);
        self.w[over] = a64::b((self.w.len() - over) as i32);
    }

    /// `n` added to the count of instructions run, where it is kept (R083); nothing
    /// otherwise. An addition that leaves the host's flags alone.
    fn ran(&mut self, n: u32) {
        if crate::cpu::COUNT.load(std::sync::atomic::Ordering::Relaxed) {
            if self.exits.is_some() {
                self.idle.push(self.w.len());
            }
            self.put(a64::arith_imm(true, false, false, RAN, RAN, n, false));
        }
    }

    /// One added to a counter (`--jit-count`), by T4 and T5, which are free wherever
    /// this is written.
    fn count(&mut self, counter: u32) {
        let at = std::ptr::addr_of_mut!(COUNTS) as *mut u64 as u64 + 8 * counter as u64;
        self.constant(T4, at);
        self.put(a64::mem_imm(Size::X, Op::Load, T5, T4, 0));
        self.put(a64::arith_imm(true, false, false, T5, T5, 1, false));
        self.put(a64::mem_imm(Size::X, Op::Store, T5, T4, 0));
    }

    /// A way out before the block's last instruction, after `n` of them, counted.
    fn count_exit(&mut self, n: usize) {
        if self.exits.is_some() {
            if let Some(counter) = new_counter() {
                self.count(counter);
                self.exits.as_mut().expect("counting").push((counter, n as u32));
            }
        }
    }

    /// The way out itself. Not one that can be joined: the block that begins at `at`
    /// may be this one, and the instruction is the interpreter's this time whatever
    /// begins there.
    fn bail_out(&mut self, at: u64, n: usize) {
        self.count_exit(n);
        self.ran(n as u32);
        self.put(a64::mem_imm(Size::X, Op::Store, a64::ZR, CPU, offset_of!(Cpu, left_from) as u32));
        self.constant(T0, at);
        self.put(a64::mem_imm(Size::X, Op::Store, T0, CPU, offset_of!(Cpu, rip) as u32));
        self.put(a64::movz(true, REASON, LEFT_FOR_THE_INTERPRETER as u16, 0));
        self.way_out();
    }

    /// A jump, if what the host's instruction made is not a number (the host's
    /// overflow flag after a comparison says so), to a way out written after the
    /// block's end: the instruction at `at` is the interpreter's then, which has
    /// x86's rules for it (ADR 0015, point 2).
    fn bail_if_unordered(&mut self, at: u64, n: usize) {
        self.bails.push((self.w.len(), at, n));
        self.put(a64::b_cond(Cond::Vs, 0));
    }

    /// A jump, if what the host's operation made in V0 is not a number, to code
    /// beside the block that makes it x86's, and comes back to the word after the
    /// jump (R298). `a` is the first operand (a root has none) and `b` the second:
    /// registers that still hold what they did.
    fn mend_if_unordered(&mut self, double: bool, a: Option<u8>, b: u8) {
        self.mends.push(Mend { jump: self.w.len(), double, a, b, packed: None, c: None, high_c: None, again: None, back: None });
        self.put(a64::b_cond(Cond::Vs, 0));
    }

    /// That code. What is not a number is, by x86's rule, the first operand if it
    /// is none, else the second if it is none, made quiet; else what was asked is
    /// invalid, and it is the quiet one with the sign set that carries nothing (the
    /// host's own has the sign clear). Which of two the host took is not asked: a
    /// signalling one goes before a quiet one there. What is invalid, a signalling
    /// operand too, the host said when it made V0. The sum of one that is not a
    /// number with itself is itself, made quiet.
    ///
    /// An FMA has three (R306): the two multiplied before the addend. Where its
    /// addend was seen to be no number, the host has not been asked. Of one number
    /// it is not asked at all: the result is the addend unless one of the others is
    /// no number, and the comparisons say what a signalling one says. Of every
    /// element it is asked here, with the second of the two multiplied replaced by
    /// the addend where the addend is no number: nothing is multiplied by infinity
    /// there, of which with such an addend the host says an invalid operation and
    /// x86 does not (R234). What the one replaced says, if it signals, the mending
    /// says when it asks whether it is a number.
    fn mend(&mut self, m: &Mend) {
        let back = m.back.unwrap_or(m.jump + 1) as i32;
        if let Some((t, high)) = m.packed {
            let halves = [Some((V0, m.a, m.b, m.c)), high.map(|(a, b)| (VX, a, b, m.high_c))];
            for (d, a, b, c) in halves.into_iter().flatten() {
                if let (Some((minus, turned)), Some(x), Some(z)) = (m.again, a, c) {
                    self.put(a64::vfcm(Fcm::Eq, m.double, t, z, z));
                    self.put(a64::bsl(t, b, z));
                    self.fma_addend(m.double, turned, d, z, d);
                    self.put(a64::vfmla(m.double, minus, d, x, t));
                }
                self.mend_packed(m.double, t, d, a, b, c);
            }
            self.put(a64::b(back - self.w.len() as i32));
            return;
        }
        match m.c.filter(|_| m.again.is_some()) {
            Some(z) => self.put(a64::vlogic(VLogic::Orr, V0, z, z)),
            None => self.put(a64::vfneg(m.double, V0, V0)),
        }
        for x in [Some(m.b), m.a].into_iter().flatten() {
            self.put(a64::fcmp(m.double, x, x));
            self.put(a64::fcsel(m.double, V0, x, V0, Cond::Vs));
        }
        self.put(a64::fp_arith(m.double, Fp::Add, V0, V0, V0));
        self.put(a64::b(back - self.w.len() as i32));
    }

    /// The same of every element of `d`, which the host's operation made of `a` and
    /// `b` (R303), with `t` to work in. Every element that is not a number is given
    /// the sign: those that are so by an invalid operation keep it. Then the second
    /// operand's are put in where it is none, and the first's over them (under
    /// both, an FMA's addend `c`: R306). The larger
    /// of each with itself is itself, made quiet where it is not a number, and says
    /// nothing that the operation has not said.
    fn mend_packed(&mut self, double: bool, t: u8, d: u8, a: Option<u8>, b: u8, c: Option<u8>) {
        let lane = if double { Lane::D } else { Lane::S };
        self.put(a64::vfcm(Fcm::Eq, double, t, d, d));
        self.put(a64::vnot(t, t));
        self.put(a64::vshift(VShift::Shl, lane, t, t, if double { 63 } else { 31 }));
        self.put(a64::vlogic(VLogic::Orr, d, d, t));
        for x in [c, Some(b), a].into_iter().flatten() {
            self.put(a64::vfcm(Fcm::Eq, double, t, x, x));
            self.put(a64::bif(d, x, t));
        }
        self.put(a64::vfmax(double, d, d, d));
    }

    /// A jump to that code, if an element of `of` is not a number.
    fn mend_packed_if_unordered(&mut self, double: bool, t: u8, of: u8, low: (Option<u8>, u8), high: Option<(Option<u8>, u8)>) {
        self.put(a64::fmax_across(double, t, of));
        self.put(a64::fcmp(double, t, t));
        self.mends.push(Mend { jump: self.w.len(), double, a: low.0, b: low.1, packed: Some((t, high)), c: None, high_c: None, again: None, back: None });
        self.put(a64::b_cond(Cond::Vs, 0));
    }

    /// The chain that begins with `first`, the instruction at `at`, if one does, of
    /// `room` instructions at the most (R295): MOVSD or MOVSS from memory, then two
    /// or more sums, differences, products, quotients and roots of that precision
    /// of the register it loaded. What is not a number stays so through all of them
    /// (a root is taken only of the register itself: another's would forget what
    /// was in this one), so that one look at the last result finds it in any. And
    /// the load writes the register whole, so that the chain can be begun again
    /// from it with nothing put back, by the interpreter: what is not a number, and
    /// a fault at any of its loads, are said to be at its first instruction.
    ///
    /// Additions to general registers may stand between. They are done after the
    /// check, where nothing is begun again any more, and so no later address of the
    /// chain may be made of what one of them writes: the chain ends before it.
    fn chain(&self, first: &Ins, at: u64, room: usize, refused: &Refused) -> Option<Chain> {
        if first.op != 0x110 || first.pre < 2 || first.long || !matches!(first.rm, Rm::Mem { .. }) {
            return None;
        }
        let x = first.reg;
        let read_at = |at: u64| {
            let (code, have) = self.m.code_at(at);
            read(unsafe { std::slice::from_raw_parts(code, have) }, at)
        };
        // The registers written by what is put off; what has been read and is not yet
        // known to be within the chain (an operation must come after it).
        let (mut written, mut between) = (0u16, Vec::new());
        let mut ops: Vec<(u64, Ins)> = Vec::new();
        let mut put_off: Vec<u64> = Vec::new();
        let (mut next, mut end) = (at.wrapping_add(first.len as u64), at);
        while ops.len() + put_off.len() + between.len() + 1 < room {
            let Some(ins) = read_at(next) else { break };
            let after = next.wrapping_add(ins.len as u64);
            if stack_use(&ins) != Stack::No {
                break;
            }
            match ins.op {
                0x151 | 0x158 | 0x159 | 0x15c | 0x15e => {
                    let of_it = ins.pre == first.pre && ins.vex == first.vex && !ins.long && ins.reg == x && ins.v == x;
                    let reads = match ins.rm {
                        Rm::Reg(_) => 0,
                        Rm::Mem { base, index, .. } => base.map_or(0, |r| 1u16 << r) | index.map_or(0, |(r, _)| 1 << r),
                    };
                    if !of_it || ins.op == 0x151 && ins.rm != Rm::Reg(x) || reads & written != 0 {
                        break;
                    }
                    put_off.append(&mut between);
                    ops.push((next, ins));
                    end = after;
                }
                op => {
                    let Some(to) = adds_to(op, &ins) else { break };
                    written |= 1 << to;
                    between.push(next);
                }
            }
            next = after;
        }
        if ops.len() < 2 || self.ordered && (refused.contains(&at) || ops.iter().any(|(at, _)| refused.contains(at))) {
            return None;
        }
        Some(Chain { ops, put_off, end })
    }

    /// The run that begins with `first`, the instruction at `at`, if one does, of
    /// `room` instructions at the most (R301), and what is to be looked at after it:
    /// packed sums, differences, products, quotients, roots and FMAs, with loads,
    /// copies, orders of elements, prefetches and what `run_general` takes between
    /// them. It has no store and no jump, so that nothing of it is seen from
    /// outside before its look; and its last is an operation.
    ///
    /// What is not a number stays so through every operation it goes into, in its
    /// own element: a register is looked at at the end, or what came of it is. Where
    /// one that is in no other would be written over, the run ends before.
    ///
    /// The other number is how many instructions were gone through: from none of
    /// them does a run begin that pays, if none does here.
    fn run_at(&self, first: &Ins, at: u64, room: usize, given_up: &Refused) -> (Option<Running>, usize) {
        let mut owed: Owed = [None; 16];
        let mut run = Run::default();
        let mut uppers: Vec<(u16, u16)> = Vec::new();
        let mut saves = 0;
        let mut best = None;
        let mut next = at;
        while uppers.len() < room {
            let (code, have) = self.m.code_at(next);
            let Some(ins) = read(unsafe { std::slice::from_raw_parts(code, have) }, next) else { break };
            if stack_use(&ins) != Stack::No || given_up.contains(&next) {
                break;
            }
            let d = ins.reg as usize;
            let mut writes = 0;
            if let Some((double, from)) = run_arithmetic(&ins) {
                let mut had = owed;
                for (i, o) in had.iter_mut().enumerate() {
                    if let Some((of_double, long, elsewhere)) = o {
                        *elsewhere |= from >> i & 1 == 1 && *of_double == double && (ins.long || !*long);
                    }
                }
                if had[d].is_some_and(|(_, _, elsewhere)| !elsewhere) {
                    break;
                }
                had[d] = Some((double, ins.long, false));
                owed = had;
                writes = 1 << d;
                // (The host's instructions that it has no need of in a run.)
                saves += if ins.long { 8 } else { 4 };
            } else if let Some((to, flags)) = run_general(&ins) {
                run.general |= to;
                run.record |= flags;
            } else if run_vector(&ins) {
                if owed[d].is_some_and(|(_, _, elsewhere)| !elsewhere) {
                    break;
                }
                owed[d] = None;
                writes = 1 << d;
            } else if ins.op != 0x118 {
                break;
            }
            run.low |= writes;
            uppers.push((run_reads(&ins), if ins.vex || ins.long { writes } else { 0 }));
            if run_arithmetic(&ins).is_some() {
                run.many = uppers.len() as u16;
                best = Some((run, owed, saves));
            }
            next = next.wrapping_add(ins.len as u64);
        }
        debug_assert!(run_arithmetic(first).is_some());
        let many = uppers.len().max(1);
        let pays = best.filter(|(run, owed, saves)| {
            uppers.truncate(run.many as usize);
            let looks: u32 = owed.iter().flatten().filter(|o| !o.2).map(|o| 1 + o.1 as u32).sum();
            let high = uppers.iter().fold(0, |a, u| a | u.1);
            let aside = (run.low.count_ones() + high.count_ones()).div_ceil(2) + run.general.count_ones();
            2 * saves >= RUN_PAYS * (aside + looks + 4)
        });
        (pays.map(|(run, owed, _)| Running { run, owed, bails: 0, uppers, owing: 0, spilled: 0 }), many)
    }

    /// What a run writes, put aside (R301): the code before its first instruction.
    fn put_aside(&mut self, run: &Run) {
        for r in (0..16).filter(|r| run.general >> r & 1 == 1) {
            self.put(a64::mem_imm(Size::X, Op::Store, r, CPU, (offset_of!(Cpu, aside_reg) + 8 * r as usize) as u32));
        }
        if run.record {
            for (i, r) in [REC_KIND, REC_A, REC_B].into_iter().enumerate() {
                self.put(a64::mem_imm(Size::X, Op::Store, r, CPU, (offset_of!(Cpu, aside_rec) + 8 * i) as u32));
            }
        }
        self.vectors_at(offset_of!(Cpu, aside), (0..16).filter(|i| run.low >> i & 1 == 1).map(|i| (i, i)));
    }

    /// Vector registers of the host's stored to places of 16 bytes from `at` in the
    /// CPU's record: each the number of its place, in their order, and the register.
    /// Two beside each other by one instruction.
    fn vectors_at(&mut self, at: usize, of: impl Iterator<Item = (u8, u8)>) {
        let mut of = of.peekable();
        if of.peek().is_some() {
            self.put(a64::arith_imm(true, false, false, T0, CPU, at as u32, false));
        }
        while let Some((i, x)) = of.next() {
            match of.next_if(|&(next, _)| next == i + 1) {
                Some((_, y)) => self.put(a64::stp_q(x, y, T0, 16 * i as u32)),
                None => self.put(a64::fp_mem_imm(FpSize::Q, false, x, T0, 16 * i as i32, true)),
            }
        }
    }

    /// The upper halves a run has made, stored to the CPU's record, where nothing is
    /// put back any more (R301).
    fn pay_uppers(&mut self, run: &Running) {
        // (Those no register keeps come back from aside, one by one.)
        let kept = self.kept;
        for i in (0..16u8).filter(|i| run.owing >> i & 1 == 1 && kept[*i as usize].is_none()) {
            self.aside_upper(true, V2, i);
            let off = offset_of!(Cpu, ymm) as i32 + 16 * i as i32;
            self.put(a64::fp_mem_imm(FpSize::Q, false, V2, CPU, off, true));
        }
        let of = (0..16u8).filter(|i| run.owing >> i & 1 == 1).filter_map(|i| kept[i as usize].map(|k| (i, k)));
        self.vectors_at(offset_of!(Cpu, ymm), of);
    }

    /// The place aside of the upper half of register `i` in a run (R301).
    fn aside_upper(&mut self, load: bool, rt: u8, i: u8) {
        let off = (offset_of!(Cpu, aside) + 256 + 16 * i as usize) as i32;
        self.put(a64::fp_mem_imm(FpSize::Q, load, rt, CPU, off, true));
    }

    /// A register of the host's for another upper half in a run (R301): one that
    /// keeps nothing, or else the one whose upper half is read again the latest,
    /// put aside if the CPU's record has not got it and it is still wanted.
    fn room_in_run(&mut self) -> u8 {
        let run = self.run.as_ref().unwrap();
        let now = self.now.1 - run.run.first as usize;
        let mut best: Option<(usize, u8)> = None;
        for k in (0..KEPT_MANY).filter(|k| self.held >> k & 1 == 0) {
            let Some(i) = self.kept.iter().position(|&had| had == Some(KEPT + k)) else {
                return KEPT + k;
            };
            let owing = i < 16 && run.owing >> i & 1 == 1;
            let next = match i {
                0..16 => run.uppers[now + 1..].iter().position(|&(reads, writes)| (reads | writes) >> i & 1 == 1),
                _ => None,
            };
            let when = match next {
                // The instruction itself has not read it yet.
                _ if i < 16 && run.uppers[now].0 >> i & 1 == 1 => 0,
                Some(n) if run.uppers[now + 1 + n].0 >> i & 1 == 1 => n,
                // Written before it is read: not wanted.
                Some(_) => usize::MAX,
                None if owing => usize::MAX - 1,
                None => usize::MAX,
            };
            if best.is_none_or(|(had, _)| when > had) {
                best = Some((when, KEPT + k));
            }
        }
        let (when, k) = best.expect("an instruction holds fewer registers than there are");
        if let Some(i) = self.kept.iter().position(|&had| had == Some(k)) {
            let run = self.run.as_mut().unwrap();
            if when != usize::MAX && i < 16 && run.owing & !run.spilled & 1 << i != 0 {
                run.spilled |= 1 << i;
                self.aside_upper(false, k, i as u8);
            }
        }
        k
    }

    /// The one look at what a run has made, after its last instruction, the block's
    /// `n`th (R301); all that is looked at is known to be numbers from here on. The
    /// way out is a check's (R149), which says which instruction it is.
    fn look_at_run(&mut self, run: &Running, at: u64, n: usize) {
        let mut known = [0u8; 16];
        for double in [true, false] {
            // Two at a time, each with what was before it of its own.
            let mut so_far = [None, None];
            let mut turn = 0;
            for (i, o) in run.owed.iter().enumerate() {
                let Some((_, long, _)) = o.filter(|o| o.0 == double && !o.2) else { continue };
                let i = i as u8;
                for upper in [false, true].into_iter().take(1 + long as usize) {
                    let x = match (upper, self.kept[i as usize]) {
                        (false, _) => i,
                        (true, Some(k)) => k,
                        (true, None) => {
                            self.aside_upper(true, V2, i);
                            V2
                        }
                    };
                    known[i as usize] |= numbers_in(double, upper);
                    let into = [V0, V1][turn];
                    match so_far[turn] {
                        // (V2 is for the next one: it is taken now.)
                        None if x == V2 => {
                            self.put(a64::vlogic(VLogic::Orr, into, x, x));
                            so_far[turn] = Some(into);
                        }
                        None => so_far[turn] = Some(x),
                        Some(had) => {
                            self.put(a64::vfmax(double, into, had, x));
                            so_far[turn] = Some(into);
                        }
                    }
                    turn ^= 1;
                }
            }
            let x = match so_far {
                [Some(a), Some(b)] => {
                    self.put(a64::vfmax(double, V0, a, b));
                    V0
                }
                [Some(a), None] => a,
                _ => continue,
            };
            self.put(a64::fmax_across(double, V0, x));
            self.put(a64::fcmp(double, V0, V0));
            self.checks.push((self.w.len(), n));
            self.put(a64::b_cond(Cond::Vs, 0));
        }
        self.flags = None;
        self.pay_uppers(run);
        self.begin(at, n);
        for (n, known) in self.numbers.iter_mut().zip(known) {
            *n |= known;
        }
    }

    /// A chain's load, its operations and the one check, all of them the
    /// instruction at `at`, the block's `n`th, to whoever asks. The host's
    /// operations write the low element and make the rest of the register zero,
    /// which is what the load left there.
    fn chained(&mut self, first: &Ins, ops: &[(u64, Ins)], at: u64, n: usize) {
        let (x, double) = (first.reg, first.pre == 3);
        self.seg = first.seg;
        self.begin(at, n);
        self.sse(first, at, n);
        for (_, ins) in ops {
            self.seg = ins.seg;
            self.begin(at, n);
            let b = self.fsrc(ins.rm, if double { FpSize::D } else { FpSize::S });
            self.put(match ins.op {
                0x151 => a64::fsqrt(double, x, b),
                0x158 => a64::fp_arith(double, Fp::Add, x, x, b),
                0x159 => a64::fp_arith(double, Fp::Mul, x, x, b),
                0x15c => a64::fp_arith(double, Fp::Sub, x, x, b),
                _ => a64::fp_arith(double, Fp::Div, x, x, b),
            });
        }
        self.put(a64::fcmp(double, x, x));
        self.bail_if_unordered(at, n);
        self.flags = None;
    }

    /// The vector register that holds an SSE instruction's source operand: the
    /// guest's own, or memory of `size` read into `V1`.
    fn fsrc(&mut self, rm: Rm, size: FpSize) -> u8 {
        match rm {
            Rm::Reg(s) => s,
            Rm::Mem { base, index, disp } => {
                let a = self.fplace(base, index, disp, size);
                // A whole register's worth from memory is a legacy instruction's
                // aligned operand (the moves that take any address do not come
                // this way). Behind VEX it may be anywhere (R119).
                if size == FpSize::Q && !self.vex {
                    self.at_a_multiple_at(a);
                }
                self.fmem_at(size, true, V1, a);
                V1
            }
        }
    }

    /// The low element of `d` is `low`'s and the rest of it `rest`'s: what a scalar
    /// instruction leaves. A legacy one keeps the rest of the register it writes
    /// (`rest` is `d`); one behind VEX takes it from its first source (R126), and
    /// `low` may then be the register written.
    fn merge_low(&mut self, double: bool, d: u8, rest: u8, low: u8) {
        if d == rest {
            self.put(a64::ins_low(double, d, low));
            return;
        }
        let low = if low == d {
            self.put(a64::vlogic(VLogic::Orr, V2, low, low));
            V2
        } else {
            low
        };
        self.put(a64::vlogic(VLogic::Orr, d, rest, rest));
        self.put(a64::ins_low(double, d, low));
    }

    /// The instruction being translated is the interpreter's if the address in `a`
    /// is not a multiple of 16: it has the general protection fault that x86 makes
    /// of that (R119). Nothing is changed before, and the host's flags are not
    /// touched.
    fn at_a_multiple(&mut self, a: u8) {
        if !self.strict {
            return;
        }
        let (at, n) = self.now;
        self.put(a64::ubfx(T5, a, 0, 4));
        self.bails.push((self.w.len(), at, n));
        self.put(a64::cbz(true, true, T5, 0));
    }

    /// Where the upper half of YMM register `i` is in the CPU's record, into `to`.
    fn upper_at(&mut self, to: u8, i: u8) {
        let off = offset_of!(Cpu, ymm) as u32 + 16 * i as u32;
        if off >> 12 != 0 {
            self.put(a64::arith_imm(true, false, false, to, CPU, off >> 12, true));
            self.put(a64::arith_imm(true, false, false, to, to, off & 0xfff, false));
        } else {
            self.put(a64::arith_imm(true, false, false, to, CPU, off, false));
        }
    }

    /// The mark that the upper halves are in use (`Cpu::in_use`, bit 2), set or
    /// cleared, as the interpreter has it. Set once in a block (R245).
    fn mark_upper(&mut self, set: bool) {
        if set && self.marked {
            return;
        }
        self.marked = set;
        let used = offset_of!(Cpu, in_use) as u32;
        self.put(a64::mem_imm(Size::B, Op::Load, T0, CPU, used));
        self.put(a64::movz(false, T2, if set { 4 } else { 0xfb }, 0));
        self.put(a64::logic(false, if set { Logic::Orr } else { Logic::And }, T0, T0, T2));
        self.put(a64::mem_imm(Size::B, Op::Store, T0, CPU, used));
    }

    /// VZEROUPPER (R241): every upper half nothing, and their mark cleared.
    fn vzeroupper(&mut self) {
        self.upper_at(T0, 0);
        self.put(a64::movi_16b(V0, 0));
        for i in 0..8 {
            self.put(a64::stp_q(V0, V0, T0, 32 * i));
        }
        self.kept = [None; KEPT_FOR];
        self.nothing = 0xffff;
        self.mark_upper(false);
    }

    /// A move of a whole YMM register (R241): its lower half is the XMM register,
    /// its upper half the CPU's record's, by way of V1.
    fn ymm_move(&mut self, ins: &Ins) {
        let reg = ins.reg;
        // Into the register (the odd opcodes are the stores)?
        let load = ins.op & 1 == 0 || ins.op == 0x16f;
        // VMOVAPS, VMOVAPD and VMOVDQA ask for a multiple of 32.
        let multiple = matches!(ins.op, 0x128 | 0x129) || ins.pre == 1 && matches!(ins.op, 0x16f | 0x17f);
        match ins.rm {
            Rm::Reg(other) => {
                let (to, from) = if load { (reg, other) } else { (other, reg) };
                if to != from {
                    self.put(a64::vlogic(VLogic::Orr, to, from, from));
                    let (from_upper, to_upper) = (self.upper_in(from), self.upper_out(to));
                    self.put(a64::vlogic(VLogic::Orr, to_upper, from_upper, from_upper));
                    self.upper_put(to);
                }
            }
            Rm::Mem { base, index, disp } => {
                let a = self.address(base, index, disp);
                if multiple && self.strict {
                    let (at, n) = self.now;
                    self.put(a64::ubfx(T5, a, 0, 5));
                    self.bails.push((self.w.len(), at, n));
                    self.put(a64::cbz(true, true, T5, 0));
                }
                // A store that lies across two of the guest's pages is the
                // interpreter's: where the second cannot be written, nothing is
                // written to the first (the host writes its half of it). (Its last
                // byte is less than a page on: the two addresses are of two pages
                // if bit 12 is not the same of both. R300.)
                if !load {
                    let (at, n) = self.now;
                    self.put(a64::arith_imm(true, false, false, T0, a, 31, false));
                    self.put(a64::logic(true, Logic::Eor, T0, T0, a));
                    self.bails.push((self.w.len(), at, n));
                    self.put(a64::tbnz(T0, 12, 0));
                }
                let one = !self.ordered && !self.strict;
                match (load, one) {
                    // Into the host's own first: a load that faults has changed
                    // nothing.
                    // (R289: the upper half into the register it is kept in,
                    // which nothing reads after a fault.)
                    (true, _) => {
                        let upper = self.upper_out(reg);
                        self.pair(a, V0, upper);
                        self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
                        self.upper_put(reg);
                    }
                    (false, true) => {
                        let upper = self.upper_in(reg);
                        self.put(a64::arith(true, false, false, T0, BASE, a, 0));
                        self.put(a64::stp_q(reg, upper, T0, 0));
                    }
                    // Two stores, the lower first (a fault is at the address the
                    // instruction's own would be at).
                    (false, false) => {
                        let upper = self.upper_in(reg);
                        self.fmem(FpSize::Q, false, reg, a);
                        self.put(a64::arith_imm(true, false, false, T0, a, 16, false));
                        self.fmem(FpSize::Q, false, upper, T0);
                    }
                }
            }
        }
        self.mark_upper(true);
    }

    /// A shift of every element by a count in a register or in memory (R281), of
    /// 128 bits or of 256. The count is the operand's low 64 bits (of memory 16
    /// bytes are read, whatever the width); over 127 it is made 127, by a jump
    /// and not a comparison, and the host's shift by a register is then x86's:
    /// left by the count, right by its negative, and at the element's width and
    /// over nothing left, or the sign. The host's flags are not touched.
    fn shift_by_count(&mut self, ins: &Ins) {
        let (reg, v) = (ins.reg, ins.v);
        let lane = lane_of(ins.op & 3);
        let left = ins.op >= 0x1f0;
        let shift = if matches!(ins.op, 0x1e1 | 0x1e2) { V3::Sshl } else { V3::Ushl };
        let long = ins.long;
        // (Of 256 bits the operand is of 128 all the same, and anywhere.)
        self.vex = ins.vex || long;
        let b = self.fsrc(ins.rm, FpSize::Q);
        self.vex = ins.vex && !long;
        self.put(a64::fmov_from_fp(true, T2, b));
        self.put(a64::lsr(true, T3, T2, 7));
        self.put(a64::cbz(true, false, T3, 2));
        self.put(a64::movz(true, T2, 127, 0));
        if !left {
            self.put(a64::arith(true, true, false, T2, a64::ZR, T2, 0));
        }
        self.put(a64::dup_from(lane, V2, T2));
        if long {
            let hv = self.upper_in(v);
            self.put(a64::vec3(shift, lane, V0, hv, V2));
        }
        self.put(a64::vec3(shift, lane, reg, v, V2));
        if long {
            self.upper(false, V0, reg);
            self.mark_upper(true);
        }
    }

    /// The packs and the doubling moves of 256 bits (R281): R272's of 128 bits on
    /// each half, the upper made in the host's own register before the register
    /// written is touched. (The doubles' doubling move reads all 32 bytes of
    /// memory here, where that of 128 bits reads eight.)
    fn ymm_pack_or_double(&mut self, ins: &Ins) {
        let (reg, v) = (ins.reg, ins.v);
        let (b, hb) = self.ymm_operand_in(ins.rm);
        match ins.op {
            0x112 | 0x116 => {
                let half = |d: u8, s: u8| match (ins.op, ins.pre) {
                    (0x112, 3) => a64::dup_low(Lane::D, d, s),
                    (0x112, _) => a64::vec3(V3::Trn1, Lane::S, d, s, s),
                    _ => a64::vec3(V3::Trn2, Lane::S, d, s, s),
                };
                self.put(half(V0, hb));
                self.put(half(reg, b));
                self.upper(false, V0, reg);
            }
            // The conversions between 32-bit integers and singles (R282): the
            // upper half where it is, then the lower.
            0x15b => {
                self.ints_and_singles(ins.pre, V2, hb, V0, VX);
                self.ints_and_singles(ins.pre, reg, b, V0, VX);
                self.upper(false, V2, reg);
            }
            // VSHUFPD and VSHUFPS (R282): R204's on each half. Of doubles each element has a bit of
            // the byte of its own; of singles both halves are by the same byte.
            0x1c6 => {
                let by = ins.imm as u32;
                let (hv, high) = (self.upper_in(v), self.upper_out(reg));
                if ins.pre == 1 {
                    self.two_doubles(high, (hv, by >> 2 & 1), (hb, by >> 3 & 1));
                    self.two_doubles(reg, (v, by & 1), (b, by >> 1 & 1));
                } else {
                    self.shuffle(high, hv, hb, by, VX);
                    self.shuffle(reg, v, b, by, VX);
                }
                self.upper_put(reg);
            }
            op => {
                let unsigned = matches!(op, 0x167 | 0x22b);
                let lane = if matches!(op, 0x163 | 0x167) { Lane::B } else { Lane::H };
                let hv = self.upper_in(v);
                self.put(a64::narrow(unsigned, false, lane, VX, hv));
                self.put(a64::narrow(unsigned, true, lane, VX, hb));
                self.put(a64::narrow(unsigned, false, lane, V0, v));
                self.put(a64::narrow(unsigned, true, lane, V0, b));
                self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
                self.upper(false, VX, reg);
            }
        }
        self.mark_upper(true);
    }

    /// CVTDQ2PS (no prefix), CVTPS2DQ (66h) and CVTTPS2DQ (F3h) of the sixteen bytes
    /// in `s`, into `d`, which may be `s`; `x` and `y` are two of the host's own
    /// (R282).
    ///
    /// To singles: the host's conversion, which rounds as x86 does and says "not
    /// exact" as it does. To integers: the host's, cut off; for the one that rounds,
    /// of what the host's rounding that says made (to the nearest, the host's own
    /// in a block; a single that does not fit is whole, so it says nothing wrong).
    /// Where an element is not a number the host makes 0, and where it is too
    /// large 7FFF_FFFFh, which no single that fits makes; x86 makes 8000_0000h of
    /// both (the host's too small is 8000_0000h already), and the host says
    /// "invalid" of all three as x86 does. So those elements are found and made
    /// so, and there is no way out.
    fn ints_and_singles(&mut self, pre: u8, d: u8, s: u8, x: u8, y: u8) {
        if pre == 0 {
            self.put(a64::vscvtf(d, s));
            return;
        }
        if pre == 1 {
            self.put(a64::vfrint(Whole::Said, false, x, s));
            self.put(a64::vfcvtzs(x, x));
        } else {
            self.put(a64::vfcvtzs(x, s));
        }
        // y: the elements made 7FFF_FFFFh. d: those that are numbers, less y's.
        self.put(a64::movi_top(true, y));
        self.put(a64::vec3(V3::Cmeq, Lane::S, y, x, y));
        self.put(a64::vfcm(Fcm::Eq, false, d, s, s));
        self.put(a64::vlogic(VLogic::Bic, d, d, y));
        self.put(a64::movi_top(false, y));
        self.put(a64::bsl(d, x, y));
    }

    /// A masked move (R280), of 128 bits or of 256: the elements whose top bit is
    /// set in the first source's are moved.
    ///
    /// From memory: the whole width is read into the host's own registers (a fault
    /// there has changed nothing, and the interpreter reads only what the mask
    /// names), and what the mask does not name is made zero.
    ///
    /// To memory: one element at a time behind a test of its mask's top bit, by
    /// general registers (T2 the mask's 64 bits, T3 the register's, T0 the
    /// address), so that nothing is written where the mask names nothing and an
    /// ordered block's stores are ordered ones. Where the whole width lies across
    /// two of the guest's pages the instruction is the interpreter's: within one
    /// page every store can be made or none, and a fault finds nothing written.
    fn masked(&mut self, ins: &Ins) {
        let (reg, v) = (ins.reg, ins.v);
        let Rm::Mem { base, index, disp } = ins.rm else { unreachable!("a masked move is with memory") };
        let store = matches!(ins.op, 0x22e | 0x22f | 0x28e);
        let quads = if ins.op >= 0x280 { ins.size == 64 } else { ins.op & 1 == 1 };
        let (lane, top) = if quads { (Lane::D, 63) } else { (Lane::S, 31) };
        let a = self.address(base, index, disp);
        if !store {
            if ins.long {
                self.pair(a, V0, V1);
            } else {
                self.fmem(FpSize::Q, true, V0, a);
            }
            self.put(a64::vshift(VShift::Sshr, lane, V2, v, top));
            self.put(a64::vlogic(VLogic::And, V0, V0, V2));
            if ins.long {
                let hv = self.upper_in(v);
                self.put(a64::vshift(VShift::Sshr, lane, V2, hv, top));
                self.put(a64::vlogic(VLogic::And, V1, V1, V2));
                self.upper(false, V1, reg);
                self.mark_upper(true);
            }
            self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
            return;
        }
        let halves = if ins.long { 2 } else { 1 };
        let (at, n) = self.now;
        self.put(a64::arith_imm(true, false, false, T0, a, 16 * halves - 1, false));
        self.put(a64::logic(true, Logic::Eor, T0, T0, a));
        self.bails.push((self.w.len(), at, n));
        self.put(a64::tbnz(T0, 12, 0));
        for h in 0..halves {
            let (mask, from) = if h == 0 {
                (v, reg)
            } else {
                (self.upper_in(v), self.upper_in(reg))
            };
            for q in 0..2 {
                self.put(if q == 0 { a64::fmov_from_fp(true, T2, mask) } else { a64::high_to(T2, mask) });
                self.put(if q == 0 { a64::fmov_from_fp(true, T3, from) } else { a64::high_to(T3, from) });
                let first = 16 * h + 8 * q;
                // The elements of this 64 bits: one of 64, or two of 32 (the upper
                // moved down once the lower is stored).
                let elements: &[(u32, u32)] = if quads { &[(63, 0)] } else { &[(31, 0), (63, 4)] };
                for &(bit, more) in elements {
                    let skip = self.w.len();
                    self.put(0);
                    if more != 0 {
                        self.put(a64::lsr(true, T3, T3, 32));
                    }
                    self.put(a64::arith_imm(true, false, false, T0, a, first + more, false));
                    self.mem(if quads { Size::X } else { Size::W }, Op::Store, T3, T0);
                    self.w[skip] = a64::tbz(T2, bit, (self.w.len() - skip) as i32);
                }
            }
        }
    }

    /// The upper half of YMM register `i`, into the host's `rt` or from it. From
    /// the CPU's record the first time in a block, and after that from the
    /// register of the host's it is kept in (R264); a store is to both.
    fn upper(&mut self, load: bool, rt: u8, i: u8) {
        if let (true, Some(k)) = (load, self.kept[i as usize]) {
            self.put(a64::vlogic(VLogic::Orr, rt, k, k));
            return;
        }
        self.upper_mem(load, rt, i);
        if self.run.is_some() && !load {
            return;
        }
        let k = self.keep(i);
        self.put(a64::vlogic(VLogic::Orr, k, rt, rt));
    }

    /// The upper half of YMM register `i` in the CPU's record, loaded into the
    /// host's `rt` or stored from it: at a constant from the CPU's pointer where
    /// the constant reaches (R289).
    fn upper_mem(&mut self, load: bool, rt: u8, i: u8) {
        // (R290: what is stored is no longer known to be nothing.)
        if !load {
            self.nothing &= !(1 << i);
            self.numbers[i as usize] &= !(numbers_in(true, true) | numbers_in(false, true));
            self.indexed = self.indexed.filter(|&v| v != i);
        }
        // In a run the record is written after its look (R301).
        if let Some(run) = &mut self.run {
            if !load {
                run.owing |= 1 << i;
                run.spilled &= !(1 << i);
                let k = self.keep(i);
                if k != rt {
                    self.put(a64::vlogic(VLogic::Orr, k, rt, rt));
                }
                return;
            } else if run.owing >> i & 1 == 1 {
                assert!(run.spilled >> i & 1 == 1, "an upper half a run let go of is read");
                return self.aside_upper(true, rt, i);
            }
        }
        let off = offset_of!(Cpu, ymm) as i32 + 16 * i as i32;
        if a64::reaches_scaled(4, off as i64) {
            self.put(a64::fp_mem_imm(FpSize::Q, load, rt, CPU, off, true));
        } else {
            self.upper_at(T2, i);
            self.put(a64::fp_mem_imm(FpSize::Q, load, rt, T2, 0, true));
        }
    }

    /// The register of the host's that the upper half of YMM register `i` is in,
    /// to be read and not written (R289): the one it is kept in, loaded from the
    /// CPU's record if it was not kept.
    fn upper_in(&mut self, i: u8) -> u8 {
        if let Some(k) = self.kept[i as usize] {
            self.held |= 1 << (k - KEPT);
            return k;
        }
        let k = self.keep(i);
        self.upper_mem(true, k, i);
        k
    }

    /// The register of the host's that the upper half of YMM register `i` is to
    /// be made in (R289): the one it is kept in, or one it now is; what it holds
    /// is the upper half only once `upper_put` has stored it, and the sources'
    /// registers are asked for before this one (it is not loaded).
    fn upper_out(&mut self, i: u8) -> u8 {
        self.keep(i)
    }

    /// The upper half of YMM register `i`, made in the register `upper_out` gave,
    /// stored to the CPU's record.
    fn upper_put(&mut self, i: u8) {
        let k = self.kept[i as usize].unwrap();
        self.upper_mem(false, k, i);
    }

    /// A register of the host's for the upper half of YMM register `i` to be kept
    /// in: the one it has, or the next of v20 to v31 in turn, which whatever was
    /// kept there loses.
    fn keep(&mut self, i: u8) -> u8 {
        if let Some(k) = self.kept[i as usize] {
            self.held |= 1 << (k - KEPT);
            return k;
        }
        let k = if self.run.is_some() {
            self.room_in_run()
        } else {
            while self.held >> self.keep_next & 1 == 1 {
                self.keep_next = (self.keep_next + 1) % KEPT_MANY;
            }
            KEPT + self.keep_next
        };
        self.held |= 1 << (k - KEPT);
        self.keep_next = (k - KEPT + 1) % KEPT_MANY;
        for had in self.kept.iter_mut().filter(|had| **had == Some(k)) {
            *had = None;
        }
        self.kept[i as usize] = Some(k);
        k
    }

    /// The operand of an instruction of 256 bits, all of it read: its lower half is
    /// in the register given back (the XMM register, or V1 from memory), its upper
    /// in V2.
    fn ymm_operand(&mut self, rm: Rm) -> u8 {
        match rm {
            Rm::Reg(s) => {
                self.upper(true, V2, s);
                s
            }
            Rm::Mem { base, index, disp } => {
                let a = self.address(base, index, disp);
                self.pair(a, V1, V2);
                V1
            }
        }
    }

    /// The same, its upper half where it is kept, to be read and not written
    /// (R297): the registers of the two halves.
    fn ymm_operand_in(&mut self, rm: Rm) -> (u8, u8) {
        match rm {
            Rm::Reg(s) => (s, self.upper_in(s)),
            Rm::Mem { .. } => (self.ymm_operand(rm), V2),
        }
    }

    /// The instruction is the interpreter's if any element of `a` is not a number,
    /// with `t` to work in.
    fn one_of_numbers(&mut self, double: bool, t: u8, a: u8, at: u64, n: usize) {
        self.put(a64::fmax_across(double, t, a));
        self.put(a64::fcmp(double, t, t));
        self.bail_if_unordered(at, n);
    }

    /// The smaller, or the larger, of each element of `a` and `b`, into `d`, which
    /// may be either (R255, R300): `a`'s where it is the smaller (larger), else
    /// `b`'s, x86's rule for zeros and for what is not a number. The comparison
    /// says an invalid operation of any that is not a number, as x86 does here.
    /// VX is worked in.
    fn smaller_into(&mut self, double: bool, smaller: bool, d: u8, a: u8, b: u8) {
        let (more, less) = if smaller { (b, a) } else { (a, b) };
        let by = if d == a || d == b { VX } else { d };
        self.put(a64::vfcm(Fcm::Gt, double, by, more, less));
        self.put(match () {
            _ if d == b => a64::bit(d, a, by),
            _ if d == a => a64::bif(d, b, by),
            _ => a64::bsl(d, a, b),
        });
    }

    /// The packed arithmetic of floats at 256 bits (R256): R255's on each half.
    /// Both halves are made in the host's own registers before either is written,
    /// so that the operands are whole where what is not a number is made x86's
    /// (R303); in a run they are written at once (R301).
    fn ymm_float(&mut self, ins: &Ins, at: u64, n: usize) {
        let (reg, v, double) = (ins.reg, ins.v, ins.pre == 1);
        let (b, hb) = self.ymm_operand_in(ins.rm);
        // (The square root has the operand alone.)
        let hv = if ins.op == 0x151 { hb } else { self.upper_in(v) };
        match ins.op {
            // The smaller and the larger: each half where it is to be.
            0x15d | 0x15f => {
                let smaller = ins.op == 0x15d;
                let high = self.upper_out(reg);
                self.smaller_into(double, smaller, high, hv, hb);
                self.smaller_into(double, smaller, reg, v, b);
                self.upper_put(reg);
            }
            // The rest: the upper halves into VX, the lower into V0.
            op => {
                let one = |d: u8, x: u8, y: u8| match op {
                    0x151 => a64::vfsqrt(double, d, y),
                    0x158 => a64::vfp(double, Fp::Add, d, x, y),
                    0x159 => a64::vfp(double, Fp::Mul, d, x, y),
                    0x15c => a64::vfp(double, Fp::Sub, d, x, y),
                    _ => a64::vfp(double, Fp::Div, d, x, y),
                };
                if self.run.is_some() {
                    let k = self.upper_out(reg);
                    self.put(one(k, hv, hb));
                    self.put(one(reg, v, b));
                    self.upper_put(reg);
                    self.mark_upper(true);
                    return;
                }
                // Outside a run what is not a number in either is made x86's beside
                // the block (R303): the operands stay as they are until then.
                let t = match ins.rm {
                    Rm::Reg(_) => V1,
                    Rm::Mem { .. } => self.keep(SPARE as u8),
                };
                let root = op == 0x151;
                self.put(one(VX, hv, hb));
                self.put(one(V0, v, b));
                self.put(a64::vfmax(double, t, V0, VX));
                self.mend_packed_if_unordered(double, t, t, ((!root).then_some(v), b), Some(((!root).then_some(hv), hb)));
                self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
                let k = self.upper_out(reg);
                self.put(a64::vlogic(VLogic::Orr, k, VX, VX));
                self.upper_put(reg);
                let _ = (at, n);
            }
        }
        self.mark_upper(true);
    }

    /// The addend of an FMA of every element (R258), `z`, into the host's `acc`
    /// (which may be `z`), with `t` to work in: as it is, or with its sign turned
    /// in the elements whose bit of `turned` is set (bit 0 the even ones, bit 1
    /// the odd), for the forms that take the addend off.
    fn fma_addend(&mut self, double: bool, turned: u8, acc: u8, z: u8, t: u8) {
        match turned {
            0 => {
                if acc != z {
                    self.put(a64::vlogic(VLogic::Orr, acc, z, z));
                }
            }
            3 => self.put(a64::vfneg(double, acc, z)),
            _ => {
                self.put(a64::vfneg(double, t, z));
                if acc != z {
                    self.put(a64::vlogic(VLogic::Orr, acc, z, z));
                }
                let first = (turned == 2) as u32;
                if double {
                    self.put(a64::ins_d(acc, first, t, first));
                } else {
                    for i in [first, first + 2] {
                        self.put(a64::ins_s(acc, i, t, i));
                    }
                }
            }
        }
    }

    /// One half of an FMA in a run (R301), `x` by `y` and `z` added, into `d` with
    /// nothing looked at: in its place where `d` is the addend. V0 and VX are worked
    /// in.
    fn fma_in_run(&mut self, double: bool, (minus, turned): (bool, u8), d: u8, (x, y, z): (u8, u8, u8)) {
        let acc = if d == z && (turned == 0 || d != x && d != y) { d } else { V0 };
        self.fma_addend(double, turned, acc, z, VX);
        self.put(a64::vfmla(double, minus, acc, x, y));
        if acc != d {
            self.put(a64::vlogic(VLogic::Orr, d, acc, acc));
        }
    }

    /// The FMAs of every element (R258), at 128 bits and at 256: the host's FMLA
    /// and FMLS, which add a product to a register and take it off, rounding once
    /// as x86's do. The opcode's high half says which two are multiplied and
    /// which is the addend, as for one number (R248); its low half whether the
    /// product is taken off (FMLS: the two "negated" ones) and where the addend's
    /// sign is turned first. Everything is made in the host's own registers, and
    /// is a number in every element, before anything of the guest's is written.
    fn fma_packed(&mut self, ins: &Ins, at: u64, n: usize) {
        let (reg, v, double) = (ins.reg, ins.v, ins.size == 64);
        let (x, y, z) = fma_operands(ins.op);
        let (minus, turned) = match ins.op & 0xf {
            6 => (false, 1),
            7 => (false, 2),
            8 => (false, 0),
            0xa => (false, 3),
            0xc => (true, 0),
            _ => (true, 3),
        };
        // As R248, an addend that is not a number in any element is the
        // interpreter's before the host is asked (of nothing times infinity and
        // such an addend the host says an invalid operation, and x86 does not:
        // R234). Not looked at where it is known to be numbers alone: the register,
        // if it is one, was made so in this block (R297).
        let addend = match (z, ins.rm) {
            (0, _) => Some(reg),
            (1, _) => Some(v),
            (_, Rm::Reg(s)) => Some(s),
            _ => None,
        };
        let known = addend.map_or(0, |r| self.numbers[r as usize]);
        let known = |upper: bool| known & numbers_in(double, upper) != 0;
        if !ins.long {
            let c = self.fsrc(ins.rm, FpSize::Q);
            let of = [reg, v, c];
            if self.run.is_some() {
                return self.fma_in_run(double, (minus, turned), reg, (of[x], of[y], of[z]));
            }
            let seen = (!known(false)).then(|| self.fma_addend_seen(double, V2, of[z], (minus, turned), at, n)).flatten();
            self.fma_addend(double, turned, V0, of[z], V2);
            self.put(a64::vfmla(double, minus, V0, of[x], of[y]));
            self.put(a64::fmax_across(double, V2, V0));
            self.put(a64::fcmp(double, V2, V2));
            for (jump, again) in [(seen, Some((minus, turned))), (Some(self.w.len()), None)] {
                let Some(jump) = jump else { continue };
                self.mends.push(Mend { jump, double, a: Some(of[x]), b: of[y], packed: Some((V2, None)), c: Some(of[z]), high_c: None, again, back: Some(self.w.len() + 1) });
            }
            self.put(a64::b_cond(Cond::Vs, 0));
            self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
            return;
        }
        let (b, hb) = self.ymm_operand_in(ins.rm);
        let low = [reg, v, b];
        let high = [self.upper_in(reg), self.upper_in(v), hb];
        if self.run.is_some() {
            self.fma_in_run(double, (minus, turned), high[0], (high[x], high[y], high[z]));
            self.fma_in_run(double, (minus, turned), reg, (low[x], low[y], low[z]));
            self.upper_put(reg);
            self.mark_upper(true);
            return;
        }
        // What is to work in where anything is mended: the operands stay as they
        // are until then (as R303's).
        let t = match ins.rm {
            Rm::Reg(_) => V1,
            Rm::Mem { .. } => self.keep(SPARE as u8),
        };
        let seen = match (known(false), known(true)) {
            (false, false) => {
                self.put(a64::vfmax(double, VX, low[z], high[z]));
                self.fma_addend_seen(double, VX, VX, (minus, turned), at, n)
            }
            (false, true) => self.fma_addend_seen(double, VX, low[z], (minus, turned), at, n),
            (true, false) => self.fma_addend_seen(double, VX, high[z], (minus, turned), at, n),
            (true, true) => None,
        };
        // The upper halves into VX, then the lower into V0.
        self.fma_addend(double, turned, VX, high[z], V0);
        self.put(a64::vfmla(double, minus, VX, high[x], high[y]));
        self.fma_addend(double, turned, V0, low[z], t);
        self.put(a64::vfmla(double, minus, V0, low[x], low[y]));
        self.put(a64::vfmax(double, t, V0, VX));
        self.put(a64::fmax_across(double, t, t));
        self.put(a64::fcmp(double, t, t));
        for (jump, again) in [(seen, Some((minus, turned))), (Some(self.w.len()), None)] {
            let Some(jump) = jump else { continue };
            self.mends.push(Mend { jump, double, a: Some(low[x]), b: low[y], packed: Some((t, Some((Some(high[x]), high[y])))), c: Some(low[z]), high_c: Some(high[z]), again, back: Some(self.w.len() + 1) });
        }
        self.put(a64::b_cond(Cond::Vs, 0));
        self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
        let k = self.upper_out(reg);
        self.put(a64::vlogic(VLogic::Orr, k, VX, VX));
        self.upper_put(reg);
        self.mark_upper(true);
    }

    /// The look at an FMA's addend before the host is asked (R234), `a` with `t` to
    /// work in: where the jump is that is taken if an element is not a number, to
    /// code beside the block that does the FMA x86's way (R306, `mend`). The two
    /// that take the addend off in every other element have no such code: theirs
    /// is the interpreter's then.
    fn fma_addend_seen(&mut self, double: bool, t: u8, a: u8, (_, turned): (bool, u8), at: u64, n: usize) -> Option<usize> {
        if !matches!(turned, 0 | 3) {
            self.one_of_numbers(double, t, a, at, n);
            return None;
        }
        self.put(a64::fmax_across(double, t, a));
        self.put(a64::fcmp(double, t, t));
        self.put(a64::b_cond(Cond::Vs, 0));
        Some(self.w.len() - 1)
    }

    /// The blends by a register at 256 bits (R258): R249's on each half. Both
    /// halves are made before either is written.
    fn ymm_blend(&mut self, ins: &Ins) {
        let (reg, v, by) = (ins.reg, ins.v, ins.imm as u8 >> 4);
        let lane = match ins.op {
            0x34c => Lane::B,
            0x34a => Lane::S,
            _ => Lane::D,
        };
        let sign = (8 << lane as u32) - 1;
        let (b, hb) = self.ymm_operand_in(ins.rm);
        let (h_by, hv) = (self.upper_in(by), self.upper_in(v));
        self.put(a64::vshift(VShift::Sshr, lane, V0, h_by, sign));
        self.put(a64::bsl(V0, hb, hv));
        self.put(a64::vshift(VShift::Sshr, lane, VX, by, sign));
        self.put(a64::bsl(VX, b, v));
        self.put(a64::vlogic(VLogic::Orr, reg, VX, VX));
        self.upper(false, V0, reg);
        self.mark_upper(true);
    }

    /// One of `is_ymm_lane` on 128 bits (R257; before it, written where each is
    /// read): `d` from the first source `a` and the operand `b`, with the host's
    /// `t` to work in. `d` may be `a` or `b`; `t` is none of them.
    fn lane(&mut self, ins: &Ins, d: u8, a: u8, b: u8, t: u8) {
        let by = ins.imm as u8 as u32;
        match ins.op {
            // PSHUFD: each element is the operand's element that two bits of the
            // constant name.
            // (R274.) PSHUFLW (F2h) and PSHUFHW (F3h): the same of the four
            // 16-bit elements of the lower half, or of the upper; the other half
            // is the operand's. The operand whole, then the elements that are
            // not their own.
            0x170 if ins.pre >= 2 => {
                let first = if ins.pre == 2 { 4 } else { 0 };
                let pick = |i: u32| by >> (2 * i) & 3;
                let to = if b == d { t } else { d };
                self.put(a64::vlogic(VLogic::Orr, to, b, b));
                for i in (0..4).filter(|&i| pick(i) != i) {
                    self.put(a64::ins_h(to, first + i, b, first + pick(i)));
                }
                if to != d {
                    self.put(a64::vlogic(VLogic::Orr, d, to, to));
                }
            }
            0x170 => self.shuffle(d, b, b, by, t),
            // The shifts of every element by a constant. By the element's width or
            // more, x86 gives nothing (or, with the sign, the sign everywhere); the
            // host's instruction has no such count.
            0x171..=0x173 => {
                let lane = lane_of(ins.op - 0x170);
                let bits = 8u32 << lane as u32;
                match (ins.reg & 7, by) {
                    (_, 0) if d == b => {}
                    (_, 0) => self.put(a64::vlogic(VLogic::Orr, d, b, b)),
                    // The whole register by bytes: to the right (3) what comes in
                    // at the top is nothing, to the left (7) at the bottom.
                    (3 | 7, 16..) => self.put(a64::vlogic(VLogic::Eor, d, d, d)),
                    (3, _) => {
                        self.put(a64::vlogic(VLogic::Eor, t, t, t));
                        self.put(a64::ext(d, b, t, by));
                    }
                    (7, _) => {
                        self.put(a64::vlogic(VLogic::Eor, t, t, t));
                        self.put(a64::ext(d, t, b, 16 - by));
                    }
                    (4, _) => self.put(a64::vshift(VShift::Sshr, lane, d, b, by.min(bits - 1))),
                    (_, _) if by >= bits => self.put(a64::vlogic(VLogic::Eor, d, d, d)),
                    (2, _) => self.put(a64::vshift(VShift::Ushr, lane, d, b, by)),
                    _ => self.put(a64::vshift(VShift::Shl, lane, d, b, by)),
                }
            }
            // PSHUFB (R123): each byte is the first source's byte that the low four
            // bits of the operand's byte name, or nothing if that byte's top bit
            // is set. The host's table gives nothing for a number of 16 or more:
            // the bits between are taken out, and the top bit left makes it one.
            0x200 => {
                self.put(a64::movi_16b(t, 0x8f));
                self.put(a64::vlogic(VLogic::And, t, t, b));
                self.put(a64::tbl(d, a, t));
            }
            // PALIGNR (R123): the first source above the operand, as 32 bytes, moved
            // right by the constant's count of bytes; the lowest 16 are the result.
            _ => match by {
                0 if d == b => {}
                0 => self.put(a64::vlogic(VLogic::Orr, d, b, b)),
                1..=15 => self.put(a64::ext(d, b, a, by)),
                16 if d == a => {}
                16 => self.put(a64::vlogic(VLogic::Orr, d, a, a)),
                17..=31 => {
                    self.put(a64::vlogic(VLogic::Eor, t, t, t));
                    self.put(a64::ext(d, a, t, by - 16));
                }
                _ => self.put(a64::vlogic(VLogic::Eor, d, d, d)),
            },
        }
    }

    /// One of `is_ymm_lane` at 256 bits (R257): `lane` on the upper halves, in the
    /// host's own registers, and on the lower. The operand is all read before
    /// anything is written; the shifts write the register vvvv names.
    fn ymm_lane(&mut self, ins: &Ins) {
        let d = if matches!(ins.op, 0x171..=0x173) { ins.v } else { ins.reg };
        let (b, b_upper) = match ins.rm {
            Rm::Reg(s) => (s, self.upper_in(s)),
            Rm::Mem { base, index, disp } => {
                let a = self.address(base, index, disp);
                self.pair(a, V1, V2);
                (V1, V2)
            }
        };
        // (PSHUFB and PALIGNR have a first source; the others do not read it.
        // R289: the upper halves where they are kept.)
        let a_upper = if matches!(ins.op, 0x200 | 0x30f) { self.upper_in(ins.v) } else { b_upper };
        let d_upper = self.upper_out(d);
        self.lane(ins, d_upper, a_upper, b_upper, VX);
        self.upper_put(d);
        self.lane(ins, d, ins.v, b, V0);
        self.mark_upper(true);
    }

    /// VINSERTF128 and VINSERTI128, VEXTRACTF128 and VEXTRACTI128 (R257): the
    /// half the byte's bit 0 names. What is read is read before anything is
    /// written.
    fn ymm_half(&mut self, ins: &Ins) {
        let (reg, v, high) = (ins.reg, ins.v, ins.imm & 1 == 1);
        if ins.op & 1 == 0 {
            // Into the register: the first source with that half the operand's
            // 128 bits (which behind VEX may be anywhere in memory).
            self.vex = true;
            let b = self.fsrc(ins.rm, FpSize::Q);
            self.vex = false;
            if high {
                self.upper(false, b, reg);
                if reg != v {
                    self.put(a64::vlogic(VLogic::Orr, reg, v, v));
                }
            } else {
                if reg != v {
                    let hv = self.upper_in(v);
                    self.upper(false, hv, reg);
                }
                if reg != b {
                    self.put(a64::vlogic(VLogic::Orr, reg, b, b));
                }
            }
        } else {
            // Out of it: to an XMM register, whose upper half is then nothing, or
            // to 128 bits of memory.
            let half = if high {
                self.upper_in(reg)
            } else {
                reg
            };
            match ins.rm {
                Rm::Reg(s) => {
                    if s != half {
                        self.put(a64::vlogic(VLogic::Orr, s, half, half));
                    }
                    self.put(a64::movi_16b(VX, 0));
                    self.upper(false, VX, s);
                }
                Rm::Mem { base, index, disp } => {
                    let a = self.fplace(base, index, disp, FpSize::Q);
                    self.fmem_at(FpSize::Q, false, half, a);
                }
            }
        }
        self.mark_upper(true);
    }

    /// The registers of the host's that hold the numbers of bytes for a lookup by
    /// the numbers of elements of 32 bits in YMM register `v`, its lower half's and
    /// its upper's (R268). The eight numbers are put side by side in 16 bits each
    /// (R300); the three bits of each, times four, in both its bytes (to the top and
    /// back down, then the even bytes twice over); each of those pairs twice over;
    /// and 0 to 3 added: the numbers of the element's four bytes. Once made they are kept with the upper halves (R299), and are good
    /// until `v` is written or one of the two registers is taken for another.
    fn bytes_of_elements(&mut self, v: u8) -> (u8, u8) {
        if let (Some(i), Some(_), Some(_)) = (self.indexed, self.kept[BYTES_LOW], self.kept[BYTES_HIGH])
            && i == v
        {
            return (self.keep(BYTES_LOW as u8), self.keep(BYTES_HIGH as u8));
        }
        let hv = self.upper_in(v);
        let (low, high) = (self.keep(BYTES_LOW as u8), self.keep(BYTES_HIGH as u8));
        let made = self.kept[BYTES_FROM].is_some();
        let from = self.keep(BYTES_FROM as u8);
        if !made {
            self.constant(T0, 0x0302_0100);
            self.put(a64::dup_from(Lane::S, from, T0));
        }
        self.put(a64::vec3(V3::Uzp1, Lane::H, VX, v, hv));
        self.put(a64::vshift(VShift::Shl, Lane::H, VX, VX, 13));
        self.put(a64::vshift(VShift::Ushr, Lane::H, VX, VX, 11));
        self.put(a64::vec3(V3::Trn1, Lane::B, VX, VX, VX));
        for (to, zip) in [(low, V3::Zip1), (high, V3::Zip2)] {
            self.put(a64::vec3(zip, Lane::H, to, VX, VX));
            self.put(a64::vec3(V3::Add, Lane::B, to, to, from));
        }
        self.indexed = Some(v);
        (low, high)
    }

    /// The permutes across the halves (R268). What is read is all read before
    /// anything is written; the source's lower half is in a register (the
    /// guest's, or V1 from memory) and its upper in V2.
    fn ymm_across(&mut self, ins: &Ins) {
        let (reg, v) = (ins.reg, ins.v);
        let (b, hb) = self.ymm_operand_in(ins.rm);
        if ins.op >= 0x300 {
            // VPERMQ and VPERMPD: two bits of the byte for each element of 64
            // bits, the lowest first. The lower half is made in VX, for the source
            // may be the register written.
            let byte = ins.imm as u32;
            let from = |i: u32| {
                let one = byte >> (2 * i) & 3;
                (if one < 2 { b } else { hb }, one & 1)
            };
            self.two_doubles(VX, from(0), from(1));
            let high = self.upper_out(reg);
            self.two_doubles(high, from(2), from(3));
            self.put(a64::vlogic(VLogic::Orr, reg, VX, VX));
            self.upper_put(reg);
        } else {
            // VPERMD and VPERMPS: the source's halves side by side in V1 and V2
            // are the table of a TBL of two registers, by the numbers of bytes.
            if b != V1 {
                self.put(a64::vlogic(VLogic::Orr, V1, b, b));
                self.put(a64::vlogic(VLogic::Orr, V2, hb, hb));
            }
            let (low, high) = self.bytes_of_elements(v);
            let to = self.upper_out(reg);
            self.put(a64::tbl2(to, V1, high));
            self.put(a64::tbl2(reg, V1, low));
            self.upper_put(reg);
        }
        self.mark_upper(true);
    }

    /// VPERMILPD by a byte and VPERM2F128, of 256 bits (R256). What is read is all
    /// read before anything is written.
    fn ymm_permute(&mut self, ins: &Ins) {
        let (reg, v, byte) = (ins.reg, ins.v, ins.imm as u8);
        if ins.op == 0x305 {
            // Each half's two doubles, each either of that half's: two bits of
            // the byte a half, the lower bit for the lower double.
            let (b, hb) = self.ymm_operand_in(ins.rm);
            let pick = |d: u8, s: u8, bits: u8| match bits & 3 {
                0 => Some(a64::vec3(V3::Zip1, Lane::D, d, s, s)),
                1 => Some(a64::ext(d, s, s, 8)),
                2 => (d != s).then(|| a64::vlogic(VLogic::Orr, d, s, s)),
                _ => Some(a64::vec3(V3::Zip2, Lane::D, d, s, s)),
            };
            if let Some(word) = pick(reg, b, byte) {
                self.put(word);
            }
            if let Some(word) = pick(V2, hb, byte >> 2) {
                self.put(word);
            }
            self.upper(false, V2, reg);
        } else {
            // Each half of the result one of four, the first source's two and the
            // operand's two, or nothing (bit 3 of its four bits of the byte). An
            // operand in memory is all read; of the registers' upper halves, those
            // asked for.
            let (low, high) = (byte & 0xf, byte >> 4);
            let asked = |h: u8| [low, high].iter().any(|s| s & 8 == 0 && s & 3 == h);
            let (b, hb) = match ins.rm {
                Rm::Reg(s) if !asked(3) => (s, s),
                rm => self.ymm_operand_in(rm),
            };
            let hv = if asked(1) { self.upper_in(v) } else { v };
            let half = |s: u8| match s & 3 {
                0 => v,
                1 => hv,
                2 => b,
                _ => hb,
            };
            // What the lower half is to be, out of the way if it is the upper half
            // of the register written (R299: it is read where it is kept).
            let mut from = half(low);
            if low & 8 == 0 && Some(from) == self.kept[reg as usize] {
                self.put(a64::vlogic(VLogic::Orr, V0, from, from));
                from = V0;
            }
            // The upper half first, to the record: every register read is still
            // as it was.
            if high & 8 != 0 {
                self.put(a64::movi_16b(VX, 0));
                self.upper(false, VX, reg);
            } else {
                self.upper(false, half(high), reg);
            }
            if low & 8 != 0 {
                self.put(a64::movi_16b(reg, 0));
            } else if from != reg {
                self.put(a64::vlogic(VLogic::Orr, reg, from, from));
            }
        }
        self.mark_upper(true);
    }

    /// The 32 bytes at the guest's address `a`, into two of the host's own registers:
    /// by one instruction where the block is neither ordered nor checked for its
    /// bounds, else by two accesses, the lower first (a fault is at the address the
    /// instruction's own would be at). Nothing of the guest's is changed by it.
    fn pair(&mut self, a: u8, low: u8, high: u8) {
        if !self.ordered && !self.strict {
            self.put(a64::arith(true, false, false, T0, BASE, a, 0));
            self.put(a64::ldp_q(low, high, T0, 0));
        } else {
            self.fmem(FpSize::Q, true, low, a);
            self.put(a64::arith_imm(true, false, false, T0, a, 16, false));
            self.fmem(FpSize::Q, true, high, T0);
        }
    }

    /// PMOVMSKB's sixteen bits of the vector `s`, into the general register `d`: the
    /// top bit of each of the sixteen bytes. Each byte to 0 or 1; then pairs, fours
    /// and eights of them gathered into the lowest byte of each half, by adding to
    /// each element itself moved right.
    fn mask(&mut self, d: u8, s: u8) {
        self.put(a64::vshift(VShift::Ushr, Lane::B, V0, s, 7));
        self.put(a64::vshift(VShift::Usra, Lane::H, V0, V0, 7));
        self.put(a64::vshift(VShift::Usra, Lane::S, V0, V0, 14));
        self.put(a64::vshift(VShift::Usra, Lane::D, V0, V0, 28));
        self.put(a64::umov_b(d, V0, 0));
        self.put(a64::umov_b(T0, V0, 8));
        self.put(a64::arith(false, false, false, d, d, T0, 8));
    }

    /// MOVMSKPS's four bits of the vector `s`, or MOVMSKPD's two, into the general
    /// register `d` (R269): each element's sign to 0 or 1, the two of singles in
    /// each half gathered as `mask` gathers, and the halves' lowest bytes.
    fn signs(&mut self, double: bool, d: u8, s: u8) {
        if double {
            self.put(a64::vshift(VShift::Ushr, Lane::D, V0, s, 63));
        } else {
            self.put(a64::vshift(VShift::Ushr, Lane::S, V0, s, 31));
            self.put(a64::vshift(VShift::Usra, Lane::D, V0, V0, 31));
        }
        self.put(a64::umov_b(d, V0, 0));
        self.put(a64::umov_b(T0, V0, 8));
        self.put(a64::arith(false, false, false, d, d, T0, if double { 1 } else { 2 }));
    }

    /// A comparison of floats into `d`, all ones where it holds (R255; R269: all
    /// 32 kinds, which are sixteen, each with and without a signal). `a` is the
    /// first source and `b` the second, and `d` may be either; `t` and `u` are two
    /// more registers, worked in by the kinds that are not the host's.
    ///
    /// Those twenty (`compares_as_the_hosts`) are made of what the host has that
    /// says what x86 says of what is not a number, with no look at the operands
    /// and no jump (R309; R308 made them beside the block):
    ///
    /// - The orders that are quiet. The larger of the two (FMAX), or the smaller,
    ///   is not a number if either is not, and says an invalid operation of a
    ///   signalling one alone, as x86 does for every kind; and FCMEQ is as quiet.
    ///   The larger is the first where the first is not less, the smaller where it
    ///   is not greater: that is GE and LE, in order. LT is that the larger is the
    ///   second and the two are not equal (which does not wait for the larger: 1%
    ///   of `a < b` over asking whether the larger is itself). Their opposites are
    ///   the same turned.
    /// - Equal or not in order, and not equal and in order: FCMEQ, and whether the
    ///   larger is itself.
    /// - Those that signal of any that is not a number, where FCMEQ would not: the
    ///   host's orders both ways, which signal so, or one for the signal alone.
    /// - Never and always: the signal alone.
    fn compare_into(&mut self, packed: bool, double: bool, d: u8, t: u8, u: u8, a: u8, b: u8, kind: u8) {
        let fcm = if packed { a64::vfcm } else { a64::fcm };
        let mut not = false;
        match kind {
            _ if compares_as_the_hosts(kind) => {
                let kind = kind & 15;
                match kind {
                    0 | 4 => self.put(fcm(Fcm::Eq, double, d, a, b)),
                    1 | 5 => self.put(fcm(Fcm::Gt, double, d, b, a)),
                    2 | 6 => self.put(fcm(Fcm::Ge, double, d, b, a)),
                    9 | 13 => self.put(fcm(Fcm::Ge, double, d, a, b)),
                    10 | 14 => self.put(fcm(Fcm::Gt, double, d, a, b)),
                    // ORD: each is equal to itself.
                    _ if a == b => self.put(fcm(Fcm::Eq, double, d, a, a)),
                    _ => {
                        self.put(fcm(Fcm::Eq, double, t, a, a));
                        self.put(fcm(Fcm::Eq, double, d, b, b));
                        self.put(a64::vlogic(VLogic::And, d, d, t));
                    }
                }
                not = matches!(kind, 3 | 4 | 5 | 6 | 9 | 10);
            }
            // LT, LE, GE and GT in order, and their opposites.
            17 | 18 | 21 | 22 | 25 | 26 | 29 | 30 => {
                self.put(a64::extreme(matches!(kind, 17 | 21 | 25 | 29), packed, double, t, a, b));
                if matches!(kind, 18 | 22 | 25 | 29) {
                    self.put(fcm(Fcm::Eq, double, d, t, a));
                    not = matches!(kind, 22 | 25);
                } else {
                    self.put(fcm(Fcm::Eq, double, u, t, b));
                    self.put(fcm(Fcm::Eq, double, t, a, b));
                    self.put(if matches!(kind, 17 | 30) { a64::vlogic(VLogic::Bic, d, u, t) } else { a64::vlogic(VLogic::Orn, d, t, u) });
                }
            }
            // Equal or not in order; not equal and in order.
            8 | 12 => {
                self.put(a64::extreme(true, packed, double, t, a, b));
                self.put(fcm(Fcm::Eq, double, u, a, b));
                self.put(fcm(Fcm::Eq, double, t, t, t));
                self.put(if kind == 8 { a64::vlogic(VLogic::Orn, d, u, t) } else { a64::vlogic(VLogic::Bic, d, t, u) });
            }
            // Equal, and not equal, with the signal.
            16 | 20 => {
                self.put(fcm(Fcm::Ge, double, u, a, b));
                self.put(fcm(Fcm::Eq, double, d, a, b));
                not = kind == 20;
            }
            // Greater or less (not equal and in order; its opposite is equal or not
            // in order), and either not less (in order; its opposite is not).
            19 | 23 | 24 | 28 => {
                let op = || if matches!(kind, 24 | 28) { Fcm::Gt } else { Fcm::Ge };
                self.put(fcm(op(), double, u, a, b));
                self.put(fcm(op(), double, t, b, a));
                self.put(a64::vlogic(VLogic::Orr, d, u, t));
                not = matches!(kind, 19 | 24);
            }
            // Never and always.
            _ => {
                self.put(if kind >= 16 { fcm(Fcm::Ge, double, u, a, b) } else { a64::extreme(true, packed, double, u, a, b) });
                self.put(a64::vlogic(VLogic::Eor, d, d, d));
                not = kind & 15 == 15;
            }
        }
        if not {
            self.put(a64::vnot(d, d));
        }
    }

    /// BLENDPS and VPBLENDD (`double` false) or BLENDPD by a byte's bits, into `d`,
    /// which may be either (R269): each element `b`'s where its bit is set, else
    /// `a`'s. One of the two whole, if it is not there already, and the other's put
    /// in, whichever way is the shorter (R300).
    fn blend_into(&mut self, double: bool, d: u8, a: u8, b: u8, bits: u8) {
        let many = if double { 2 } else { 4 };
        let all = (1 << many) - 1;
        let bits = if a == b { 0 } else { bits & all };
        // Two singles side by side are put in at once.
        let one = |put: u8, i: u32| double || put >> i & 1 != put >> (i ^ 1) & 1;
        let words = |put: u8| (0..many).filter(|&i| put >> i & 1 != 0 && (one(put, i) || i & 1 == 0)).count();
        let ways = [(a, b, bits), (b, a, !bits & all)].into_iter().filter(|&(base, other, put)| d == base || d != other || put == 0);
        let (base, other, put) = ways.min_by_key(|&(base, _, put)| words(put) + (d != base) as usize).unwrap();
        if d != base {
            self.put(a64::vlogic(VLogic::Orr, d, base, base));
        }
        for i in (0..many).filter(|&i| put >> i & 1 != 0) {
            match (double, one(put, i)) {
                (true, _) => self.put(a64::ins_d(d, i, other, i)),
                (_, true) => self.put(a64::ins_s(d, i, other, i)),
                _ if i & 1 == 0 => self.put(a64::ins_d(d, i / 2, other, i / 2)),
                _ => {}
            }
        }
    }

    /// Two elements of 64 bits into `d`: the one of the register and the number
    /// that `low` says, and above it `high`'s (R300). `d` may be either register.
    fn two_doubles(&mut self, d: u8, low: (u8, u32), high: (u8, u32)) {
        let ((x, i), (y, j)) = (low, high);
        match (i, j) {
            (0, 0) => self.put(a64::vec3(V3::Zip1, Lane::D, d, x, y)),
            (1, 1) => self.put(a64::vec3(V3::Zip2, Lane::D, d, x, y)),
            (1, _) => self.put(a64::ext(d, x, y, 8)),
            // Each where it is.
            _ => self.blend_into(true, d, x, y, 2),
        }
    }

    /// Four elements of 32 bits into `d`, each by two bits of `by`: the lower two
    /// `a`'s, the upper two `b`'s (SHUFPS; of one register twice, PSHUFD). `d` may
    /// be either, `t` is neither and is worked in.
    fn shuffle(&mut self, d: u8, a: u8, b: u8, by: u32, t: u8) {
        for word in shuffle_words(d, a, b, by as u8, t) {
            self.put(word);
        }
    }

    /// The compares of floats and the blends by a byte, of 256 bits (R269): each
    /// half as its instruction of 128 bits.
    fn ymm_choice(&mut self, ins: &Ins) {
        let (reg, v, double) = (ins.reg, ins.v, if ins.op == 0x1c2 { ins.pre == 1 } else { ins.op == 0x30d });
        let (b, hb) = self.ymm_operand_in(ins.rm);
        let hv = self.upper_in(v);
        if ins.op == 0x1c2 {
            let kind = ins.imm as u8;
            let high = self.upper_out(reg);
            self.compare_into(true, double, high, VX, V0, hv, hb, kind);
            self.compare_into(true, double, reg, VX, V0, v, b, kind);
            self.upper_put(reg);
        } else {
            let byte = ins.imm as u8;
            let high = self.upper_out(reg);
            self.blend_into(double, high, hv, hb, byte >> if double { 2 } else { 4 });
            self.blend_into(double, reg, v, b, byte);
            self.upper_put(reg);
        }
        self.mark_upper(true);
    }

    /// VPBROADCASTB, W, D and Q (R242): every element of the XMM register the lowest
    /// of another's, or the one in memory (which is all that is read).
    fn broadcast(&mut self, ins: &Ins) {
        // (And VBROADCASTSS and VBROADCASTSD, which are the same of floats: R256.)
        let (lane, size) = match ins.op {
            0x278 => (Lane::B, Size::B),
            0x279 => (Lane::H, Size::H),
            0x258 | 0x218 => (Lane::S, Size::W),
            _ => (Lane::D, Size::X),
        };
        match ins.rm {
            Rm::Reg(s) => self.put(a64::dup_low(lane, ins.reg, s)),
            Rm::Mem { base, index, disp } => {
                let a = self.address(base, index, disp);
                self.mem(size, Op::Load, T4, a);
                self.put(a64::dup_from(lane, ins.reg, T4));
            }
        }
    }

    /// An instruction of 256 bits that is not a move (R242): the lower halves are
    /// the XMM registers, the upper the CPU's record's, by way of V0 and V2. What
    /// is read is all read before anything is written.
    fn ymm_op(&mut self, ins: &Ins) {
        let (reg, v) = (ins.reg, ins.v);
        let upper = |e: &mut Self, load: bool, rt: u8, i: u8| e.upper(load, rt, i);
        match ins.op {
            // VPMOVMSKB: the upper half's sixteen bits above the lower's.
            0x1d7 => {
                let Rm::Reg(s) = ins.rm else { unreachable!() };
                // (R300: both halves' bits to 0 or 1 and gathered two by two, as
                // `mask` does; then, in one register, eight by eight; and the four
                // bytes that are so made put side by side.)
                let high = self.upper_in(s);
                for (to, from) in [(V0, s), (V1, high)] {
                    self.put(a64::vshift(VShift::Ushr, Lane::B, to, from, 7));
                    self.put(a64::vshift(VShift::Usra, Lane::H, to, to, 7));
                }
                self.put(a64::vec3(V3::Uzp1, Lane::B, V0, V0, V1));
                self.put(a64::vshift(VShift::Usra, Lane::H, V0, V0, 6));
                self.put(a64::vshift(VShift::Usra, Lane::S, V0, V0, 12));
                self.put(a64::vec3(V3::Uzp1, Lane::B, V0, V0, V0));
                self.put(a64::vec3(V3::Uzp1, Lane::B, V0, V0, V0));
                self.put(a64::fmov_from_fp(false, reg, V0));
            }
            // VMOVMSKPS and VMOVMSKPD (R269): the upper half's bits above the
            // lower's.
            0x150 => {
                let Rm::Reg(s) = ins.rm else { unreachable!() };
                let double = ins.pre == 1;
                // (R300: the upper half of every element, of both halves, side by
                // side in one register; four of 32 bits are gathered as of singles,
                // and eight of 16 in one step more.)
                let high = self.upper_in(s);
                if double {
                    self.put(a64::vec3(V3::Uzp2, Lane::S, V0, s, high));
                    self.signs(false, reg, V0);
                } else {
                    self.put(a64::vec3(V3::Uzp2, Lane::H, V0, s, high));
                    self.put(a64::vshift(VShift::Ushr, Lane::H, V0, V0, 15));
                    self.put(a64::vshift(VShift::Usra, Lane::S, V0, V0, 15));
                    self.put(a64::vshift(VShift::Usra, Lane::D, V0, V0, 30));
                    self.put(a64::umov_b(reg, V0, 0));
                    self.put(a64::umov_b(T0, V0, 8));
                    self.put(a64::arith(false, false, false, reg, reg, T0, 4));
                }
            }
            // Every element of both halves the one.
            op if is_broadcast(op) || matches!(op, 0x218 | 0x219) => {
                self.broadcast(ins);
                upper(self, false, reg, reg);
            }
            // VPMULUDQ (R262): PMULUDQ's three instructions on the lower halves, and
            // again on the upper.
            0x1f4 => {
                let b = match ins.rm {
                    Rm::Reg(s) => {
                        upper(self, true, V2, s);
                        s
                    }
                    Rm::Mem { base, index, disp } => {
                        let a = self.address(base, index, disp);
                        self.pair(a, V1, V2);
                        V1
                    }
                };
                upper(self, true, V0, v);
                self.put(a64::xtn_2d(VX, v));
                self.put(a64::xtn_2d(V1, b));
                self.put(a64::umull_2d(reg, VX, V1));
                self.put(a64::xtn_2d(V0, V0));
                self.put(a64::xtn_2d(V2, V2));
                self.put(a64::umull_2d(V0, V0, V2));
                upper(self, false, V0, reg);
            }
            // Element by element: the host's instruction on the lower halves, and
            // again on the upper.
            // (R289: the upper halves where they are kept.)
            op => {
                let (b, b_upper) = match ins.rm {
                    Rm::Reg(s) => (s, self.upper_in(s)),
                    Rm::Mem { base, index, disp } => {
                        let a = self.address(base, index, disp);
                        self.pair(a, V1, V2);
                        (V1, V2)
                    }
                };
                let v_upper = self.upper_in(v);
                let d_upper = self.upper_out(reg);
                self.put(lanewise(op, ins.pre, reg, v, b));
                self.put(lanewise(op, ins.pre, d_upper, v_upper, b_upper));
                self.upper_put(reg);
            }
        }
        self.mark_upper(true);
    }

    /// One SSE instruction (ADR 0015). `at` is where it is and `n` how many of the
    /// block's instructions came before it. The guest's XMM registers are the host's
    /// v0 to v15; none is changed before the instruction's load, and none at all on
    /// the way that leaves it to the interpreter.
    fn sse(&mut self, ins: &Ins, at: u64, n: usize) {
        let (reg, pre, wide) = (ins.reg, ins.pre, ins.size == 64);
        // The first source: the register written, or behind VEX one of its own.
        let v = ins.v;
        self.vex = ins.vex;
        self.held = 0;
        // The register an instruction behind VEX writes, whose upper half it makes
        // zero; none for a store to memory.
        if ins.long {
            self.vex = false;
            match ins.op {
                op if is_masked_move(op) => self.masked(ins),
                // VZEROALL (R281).
                0x177 => {
                    for i in 0..16 {
                        self.put(a64::movi_16b(i, 0));
                    }
                    self.vzeroupper();
                    return;
                }
                op if is_shift_by_count(op) => self.shift_by_count(ins),
                0x163 | 0x167 | 0x16b | 0x22b | 0x112 | 0x116 | 0x15b | 0x1c6 => self.ymm_pack_or_double(ins),
                op if is_ymm_float(op) => self.ymm_float(ins, at, n),
                op if is_ymm_lane(op) => self.ymm_lane(ins),
                op if is_ymm_half(op) => self.ymm_half(ins),
                op if is_fma_packed(op) => self.fma_packed(ins, at, n),
                0x34a..=0x34c => self.ymm_blend(ins),
                0x305 | 0x306 | 0x346 => self.ymm_permute(ins),
                op if is_ymm_across(op) => self.ymm_across(ins),
                0x1c2 | 0x30c | 0x30d | 0x302 => self.ymm_choice(ins),
                op if is_ymm_twice(op) => {
                    // 128 bits from anywhere in memory, loaded once: both halves.
                    self.vex = true;
                    let b = self.fsrc(ins.rm, FpSize::Q);
                    self.vex = false;
                    self.upper(false, b, ins.reg);
                    self.put(a64::vlogic(VLogic::Orr, ins.reg, b, b));
                    self.mark_upper(true);
                }
                op if is_lanewise(op) || matches!(op, 0x1d7 | 0x1f4 | 0x150) || is_broadcast(op) || matches!(op, 0x218 | 0x219) => self.ymm_op(ins),
                _ => self.ymm_move(ins),
            }
            // (The arithmetic tested what it made with the host's flags, as that
            // of 128 bits does below.)
            if sse_spends_flags(ins.op, ins.imm) {
                self.flags = None;
            }
            return;
        }
        let mut written = Some(reg);
        // The element of a scalar instruction: F2h is a double, F3h a single.
        let double = pre == 3;
        let low = if double { FpSize::D } else { FpSize::S };
        match ins.op {
            // The shifts by a register's count (R281).
            op if is_shift_by_count(op) => self.shift_by_count(ins),
            // The masked moves (R280); a store writes no register.
            op if is_masked_move(op) => {
                if matches!(op, 0x22e | 0x22f | 0x28e) {
                    written = None;
                }
                self.masked(ins);
            }
            // Into a register: all of it, or the low element (from a register the
            // rest of the one written is kept; from memory it is zero).
            0x110 | 0x128 | 0x16f => match (ins.rm, ins.op == 0x110 && pre >= 2) {
                (Rm::Reg(s), false) => self.put(a64::vlogic(VLogic::Orr, reg, s, s)),
                (Rm::Reg(s), true) => self.merge_low(double, reg, v, s),
                (Rm::Mem { base, index, disp }, scalar) => {
                    let size = if scalar { low } else { FpSize::Q };
                    let a = self.fplace(base, index, disp, size);
                    // MOVAPS, MOVAPD and MOVDQA ask for a multiple of 16.
                    if ins.op == 0x128 || (ins.op == 0x16f && pre == 1) {
                        self.at_a_multiple_at(a);
                    }
                    self.fmem_at(size, true, reg, a);
                }
            },
            // And out of one.
            0x111 | 0x129 | 0x17f => match (ins.rm, ins.op == 0x111 && pre >= 2) {
                (Rm::Reg(d), false) => {
                    self.put(a64::vlogic(VLogic::Orr, d, reg, reg));
                    written = Some(d);
                }
                // (The rest is the register written's own in the legacy form, which
                // is not `v` here: that is the source.)
                (Rm::Reg(d), true) => {
                    self.merge_low(double, d, if ins.vex { v } else { d }, reg);
                    written = Some(d);
                }
                (Rm::Mem { base, index, disp }, scalar) => {
                    written = None;
                    let size = if scalar { low } else { FpSize::Q };
                    let a = self.fplace(base, index, disp, size);
                    if ins.op == 0x129 || (ins.op == 0x17f && pre == 1) {
                        self.at_a_multiple_at(a);
                    }
                    self.fmem_at(size, false, reg, a);
                }
            },
            // The stores that go round the cache (R127): all 128 bits to memory at
            // a multiple of 16, behind VEX too. What they say of the cache is
            // nothing to r64m.
            0x12b | 0x1e7 => {
                let Rm::Mem { base, index, disp } = ins.rm else { unreachable!("a store round the cache to a register was read") };
                written = None;
                let a = self.address(base, index, disp);
                self.at_a_multiple(a);
                self.fmem(FpSize::Q, false, reg, a);
            }
            // MOVSHDUP (R272): the odd singles of the operand, each twice.
            0x116 if pre == 2 => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.put(a64::vec3(V3::Trn2, Lane::S, reg, b, b));
            }
            // MOVLPS and MOVLPD, MOVHPS and MOVHPD to memory (R272): the lower
            // half, and the upper.
            0x113 | 0x117 => {
                let Rm::Mem { base, index, disp } = ins.rm else { unreachable!("a half to a register was read") };
                written = None;
                let a = self.fplace(base, index, disp, FpSize::D);
                let from = if ins.op == 0x113 {
                    reg
                } else {
                    self.put(a64::ext(V0, reg, reg, 8));
                    V0
                };
                self.fmem_at(FpSize::D, false, from, a);
            }
            // Into the upper half, the lower kept: from memory, or another's lower.
            // (Behind VEX the lower is the first source's: R129.)
            0x116 => {
                let mut b = self.fsrc(ins.rm, FpSize::D);
                if reg != v {
                    if b == reg {
                        self.put(a64::vlogic(VLogic::Orr, V2, b, b));
                        b = V2;
                    }
                    self.put(a64::vlogic(VLogic::Orr, reg, v, v));
                }
                self.put(a64::ins_high(reg, b));
            }
            // MOVD and MOVQ from a general register or memory: the rest is zero.
            0x16e => match ins.rm {
                Rm::Reg(s) => self.put(a64::fmov_to_fp(wide, reg, s)),
                Rm::Mem { base, index, disp } => {
                    let size = if wide { FpSize::D } else { FpSize::S };
                    let a = self.fplace(base, index, disp, size);
                    self.fmem_at(size, true, reg, a);
                }
            },
            // MOVD and MOVQ to a general register or memory (66h).
            0x17e if pre == 1 => {
                written = None;
                match ins.rm {
                    Rm::Reg(d) => self.put(a64::fmov_from_fp(wide, d, reg)),
                    Rm::Mem { base, index, disp } => {
                    let size = if wide { FpSize::D } else { FpSize::S };
                    let a = self.fplace(base, index, disp, size);
                    self.fmem_at(size, false, reg, a);
                    }
                }
            }
            // (R287.) The extractions: the element the byte names, of 8, 16, 32
            // or 64 bits, to a general register (the rest of it clear) or to
            // memory. EXTRACTPS is PEXTRD by another name.
            0x314..=0x317 => {
                written = None;
                let (size, i) = match ins.op {
                    0x314 => (Size::B, ins.imm as u32 & 15),
                    0x315 => (Size::H, ins.imm as u32 & 7),
                    0x316 if wide => (Size::X, ins.imm as u32 & 1),
                    _ => (Size::W, ins.imm as u32 & 3),
                };
                let to = if let Rm::Reg(d) = ins.rm { d } else { T2 };
                self.put(match size {
                    Size::B => a64::umov_b(to, reg, i),
                    Size::H => a64::umov_h(to, reg, i),
                    Size::W => a64::umov_s(to, reg, i),
                    Size::X => a64::umov_d(to, reg, i),
                });
                if let Rm::Mem { base, index, disp } = ins.rm {
                    let at = self.place(base, index, disp, size as u32);
                    self.mem_at(size, Op::Store, T2, at);
                }
            }
            // PEXTRW to a general register, from an XMM register.
            0x1c5 => {
                written = None;
                let Rm::Reg(s) = ins.rm else { unreachable!() };
                self.put(a64::umov_h(reg, s, ins.imm as u32 & 7));
            }
            // MOVQ between XMM registers or from memory (F3h): the upper half zero.
            0x17e => match ins.rm {
                Rm::Reg(s) => self.put(a64::fmov(true, reg, s)),
                Rm::Mem { base, index, disp } => {
                    let a = self.fplace(base, index, disp, FpSize::D);
                    self.fmem_at(FpSize::D, true, reg, a);
                }
            },
            // MOVQ to an XMM register (its upper half zero) or to memory.
            0x1d6 => match ins.rm {
                Rm::Reg(d) => {
                    self.put(a64::fmov(true, d, reg));
                    written = Some(d);
                }
                Rm::Mem { base, index, disp } => {
                    written = None;
                    let a = self.fplace(base, index, disp, FpSize::D);
                    self.fmem_at(FpSize::D, false, reg, a);
                }
            },
            // Element by element, one instruction of the host's each (`lanewise`):
            // AND, ANDN, OR, XOR of all 128 bits, the comparisons, the sums and
            // differences, the smaller and the larger, the layings side by side.
            op if is_lanewise(op) => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.put(lanewise(op, pre, reg, v, b));
            }
            // VPBROADCASTB, W, D and Q (R242).
            op if is_broadcast(op) => self.broadcast(ins),
            // The packed arithmetic (R255): the host's on the whole register. The
            // largest of what it makes is not a number if any element is not.
            0x151 | 0x158 | 0x159 | 0x15c | 0x15e if pre < 2 => {
                let double = pre == 1;
                let b = self.fsrc(ins.rm, FpSize::Q);
                let to = if self.run.is_some() { reg } else { V0 };
                self.put(match ins.op {
                    0x151 => a64::vfsqrt(double, to, b),
                    0x158 => a64::vfp(double, Fp::Add, to, v, b),
                    0x159 => a64::vfp(double, Fp::Mul, to, v, b),
                    0x15c => a64::vfp(double, Fp::Sub, to, v, b),
                    _ => a64::vfp(double, Fp::Div, to, v, b),
                });
                if self.run.is_none() {
                    // (R303: what is not a number is made x86's beside the block.)
                    self.mend_packed_if_unordered(double, V2, V0, ((ins.op != 0x151).then_some(v), b), None);
                    self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
                }
            }
            // The packed smaller and larger (R255): where the first is smaller
            // (larger) it is taken, else the second, x86's rule for zeros and for
            // what is not a number; and the host's comparison says an invalid
            // operation of any that is not a number, as x86 does here.
            0x15d | 0x15f if pre < 2 => {
                let double = pre == 1;
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.smaller_into(double, ins.op == 0x15d, reg, v, b);
            }
            // The arithmetic of the low element: the host's, and where what it makes
            // is not a number, x86's, made beside the block (R298).
            0x151 | 0x158 | 0x159 | 0x15c | 0x15e => {
                let b = self.fsrc(ins.rm, low);
                self.put(match ins.op {
                    0x151 => a64::fsqrt(double, V0, b),
                    0x158 => a64::fp_arith(double, Fp::Add, V0, v, b),
                    0x159 => a64::fp_arith(double, Fp::Mul, V0, v, b),
                    0x15c => a64::fp_arith(double, Fp::Sub, V0, v, b),
                    _ => a64::fp_arith(double, Fp::Div, V0, v, b),
                });
                self.put(a64::fcmp(double, V0, V0));
                self.mend_if_unordered(double, (ins.op != 0x151).then_some(v), b);
                self.merge_low(double, reg, v, V0);
            }
            // The FMAs of one number (R248): the host's, which round once as
            // x86's do, where what they make is a number. The opcode's high half
            // says which two are multiplied and which is added: the register
            // written, vvvv's, the operand (132: the first by the third; 213: the
            // second by the first; 231: the second by the third).
            op if is_fma(op) => {
                let double = wide;
                let c = self.fsrc(ins.rm, if double { FpSize::D } else { FpSize::S });
                let (x, y, z) = match op >> 4 & 0xf {
                    9 => (reg, c, v),
                    0xa => (v, reg, c),
                    _ => (v, c, reg),
                };
                // x86's four by the host's: the product and the addend; the product
                // less it (the host's "negated" one, of both signs turned); the
                // addend less the product; and both turned.
                let (negated, minus) = match op & 0xf {
                    9 => (false, false),
                    0xb => (true, true),
                    0xd => (false, true),
                    _ => (true, false),
                };
                // With an addend that is not a number the host is not asked: of
                // nothing times infinity and such an addend it says an invalid
                // operation, and x86 does not (R234). What x86 makes then, and of
                // any that is not a number, is made beside the block (R306).
                self.put(a64::fcmp(double, z, z));
                let before = self.mends.len();
                self.mends.push(Mend { jump: self.w.len(), double, a: Some(x), b: y, packed: None, c: Some(z), high_c: None, again: Some((false, 0)), back: None });
                self.put(a64::b_cond(Cond::Vs, 0));
                self.put(a64::fmadd(double, negated, minus, V0, x, y, z));
                self.put(a64::fcmp(double, V0, V0));
                self.mend_if_unordered(double, Some(x), y);
                self.mends[before].back = Some(self.w.len());
                self.merge_low(double, reg, reg, V0);
                let _ = (at, n);
            }
            // The FMAs of every element (R258).
            op if is_fma_packed(op) => self.fma_packed(ins, at, n),
            // STMXCSR (R249): MXCSR as the CPU's record has it, and what the blocks
            // have raised in the host's flags since the way in, as the way out adds
            // them (an invalid operation as it is, the four above it one place up).
            0x1ae => {
                written = None;
                let Rm::Mem { base, index, disp } = ins.rm else { unreachable!("STMXCSR of a register is not read") };
                self.put(a64::mrs_fpsr(T0));
                self.put(a64::ubfx(T4, T0, 1, 4));
                self.put(a64::ubfx(T0, T0, 0, 1));
                self.put(a64::arith(true, false, false, T0, T0, T4, 2));
                self.put(a64::mem_imm(Size::W, Op::Load, T4, CPU, offset_of!(Cpu, mxcsr) as u32));
                self.put(a64::logic(false, Logic::Orr, T0, T0, T4));
                self.put(a64::fmov_to_fp(false, V0, T0));
                let a = self.fplace(base, index, disp, FpSize::S);
                self.fmem_at(FpSize::S, false, V0, a);
            }
            // CMPSS and CMPSD (R249): the low element all ones where the comparison
            // holds. The host's three say an invalid operation as x86's eight do:
            // EQ, UNORD, NEQ and ORD of a signalling "not a number" alone (FCMEQ),
            // LT, LE, NLT and NLE of any (FCMGT and FCMGE, the operands changed
            // round); and of what is not a number they say no, which turned is the
            // yes of NEQ, NLT and NLE.
            0x1c2 => {
                // Of one number, or packed (R255): the same on every element.
                let packed = pre < 2;
                let double = if packed { pre == 1 } else { double };
                let b = self.fsrc(ins.rm, if packed { FpSize::Q } else { low });
                let kind = ins.imm as u8;
                if packed {
                    self.compare_into(true, double, reg, V2, V0, v, b, kind);
                } else {
                    self.compare_into(false, double, V0, V2, VX, v, b, kind);
                }
                if !packed {
                    self.merge_low(double, reg, v, V0);
                }
            }
            // The blends by a byte (R269).
            0x30c | 0x30d | 0x302 => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.blend_into(ins.op == 0x30d, reg, v, b, ins.imm as u8);
            }
            // MOVMSKPS and MOVMSKPD (R269): the sign of each element, as four bits
            // or two of a general register.
            0x150 => {
                written = None;
                let Rm::Reg(s) = ins.rm else { unreachable!() };
                self.signs(pre == 1, reg, s);
            }
            // The blends by a register (R249): each element the operand's where
            // the sign of the same element of the register that chooses is set,
            // else the first source's. That register is XMM0 for the legacy three
            // and in the byte after for those behind VEX.
            0x210 | 0x214 | 0x215 | 0x34a..=0x34c => {
                let lane = match ins.op {
                    0x210 | 0x34c => Lane::B,
                    0x214 | 0x34a => Lane::S,
                    _ => Lane::D,
                };
                let by = if ins.op < 0x300 { 0 } else { ins.imm as u8 >> 4 };
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.put(a64::vshift(VShift::Sshr, lane, V0, by, (8 << lane as u32) - 1));
                self.put(a64::bsl(V0, b, v));
                self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
            }
            // The smaller and the larger: a comparison and a choice, which is x86's
            // rule for numbers (R019).
            0x15d | 0x15f => {
                let b = self.fsrc(ins.rm, low);
                // Of what is not a number x86 says it is an invalid operation, a
                // quiet one too (R116), as the host's signalling comparison does;
                // and it is the second that is taken then, as here (R304).
                self.put(a64::fcmpe(double, v, b));
                self.put(a64::fcsel(double, V0, v, b, if ins.op == 0x15d { Cond::Mi } else { Cond::Gt }));
                self.merge_low(double, reg, v, V0);
            }
            // UCOMIS and COMIS (66h: doubles). The host's flags are the comparison's
            // if both are numbers, else 0111: two instructions and no jump. Of what
            // is not a number UCOMIS says an invalid operation if it is a signalling
            // one, and COMIS of any (R116): so do the host's two comparisons (R304).
            0x12e | 0x12f => {
                written = None;
                let double = pre == 1;
                let b = self.fsrc(ins.rm, if double { FpSize::D } else { FpSize::S });
                self.put(if ins.op == 0x12e { a64::fcmp(double, reg, b) } else { a64::fcmpe(double, reg, b) });
                self.put(a64::fccmp(double, reg, b, 0b0111, Cond::Vc));
                if !self.skip {
                    self.put(a64::fmov_from_fp(double, REC_A, reg));
                    self.put(a64::fmov_from_fp(double, REC_B, b));
                    let bits = if double { 64 } else { 32 };
                    self.put(a64::movz(true, REC_KIND, (REC_FLOAT << 8 | bits) as u16, 0));
                }
                self.flags = Some(HostFlags::Float);
            }
            // An integer of a general register or memory to a float: exact on both.
            0x12a => {
                let src = self.operand(ins, ins.rm);
                self.put(a64::scvtf(wide, double, V0, src));
                self.merge_low(double, reg, v, V0);
            }
            // A float to an integer, cut off. The host gives the largest or the
            // smallest integer for what does not fit and zero for what is not a number,
            // where x86 gives the smallest for all three; so that is chosen here, with
            // no way out.
            0x12c if wide => {
                written = None;
                let b = self.fsrc(ins.rm, low);
                self.put(a64::fcmp(double, b, b));
                self.put(a64::fcvtzs(true, double, T0, b));
                // Overflow set: not a number, or the largest (and one overflows),
                // which no float is: it is what the host gives for one too large.
                self.put(a64::ccmn_imm(true, T0, 1, 0b0001, Cond::Vc));
                self.put(a64::movz(true, T2, 0x8000, 48));
                self.put(a64::csel(true, reg, T2, T0, Cond::Vs));
            }
            // To 32 bits, by way of 64 (the largest of 32 bits is a number a double
            // can be): it must be its own lower half's extension, and a number.
            // To 32 bits: the host's conversion to 32 bits, which raises what x86
            // raises (not exact; or invalid, for what does not fit and what is not
            // a number: R116). What it gives then is not x86's, and it gives the
            // largest integer for a number just under 2^31 too, which fits: for
            // the largest, and for what is not a number, the instruction is the
            // interpreter's.
            0x12c => {
                written = None;
                let b = self.fsrc(ins.rm, low);
                self.put(a64::fcmp(double, b, b));
                self.put(a64::fcvtzs(false, double, T0, b));
                self.put(a64::ccmn_imm(false, T0, 1, 0b0001, Cond::Vc));
                self.bail_if_unordered(at, n);
                self.put(a64::mov(false, reg, T0));
            }
            // CVTDQ2PS, CVTPS2DQ and CVTTPS2DQ (R282).
            0x15b => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.ints_and_singles(pre, reg, b, V0, V2);
            }
            // CVTPS2PD and CVTPD2PS (R272): the two singles of the lower half
            // as doubles; the two doubles as singles in the lower half, the
            // upper zero. Not tested (R305): of what is not a number the host
            // makes what x86 does, the sign kept, made quiet, and of what it
            // carries the upper bits; and says of it what x86 does.
            0x15a if pre < 2 => {
                let to_double = pre == 0;
                let b = self.fsrc(ins.rm, if to_double { FpSize::D } else { FpSize::Q });
                self.put(a64::vfcvt(to_double, reg, b));
            }
            // The roundings (R272): the host's, by the way the byte names (the
            // decoder let through those the host has), where what is made is a
            // number. Of every element; and of the low one, the rest the first
            // source's.
            0x308..=0x30b => {
                let by = ins.imm as u8;
                let kind = match by {
                    _ if by & 8 == 0 => Whole::Said,
                    _ if by & 4 != 0 => Whole::Nearest,
                    _ => [Whole::Nearest, Whole::Down, Whole::Up, Whole::Cut][(by & 3) as usize],
                };
                let double = ins.op & 1 != 0;
                // (R282.) Down, up and cut off with "not whole" said: the host's
                // three say nothing, so the rounding that says (FRINTX) is made of
                // the same operand beside them and thrown away. It says so just
                // when the operand is not whole, whichever way it rounds.
                let says = by & 0xc == 0 && by & 3 != 0;
                let kind = if says { [Whole::Nearest, Whole::Down, Whole::Up, Whole::Cut][(by & 3) as usize] } else { kind };
                if ins.op < 0x30a {
                    let b = self.fsrc(ins.rm, FpSize::Q);
                    self.put(a64::vfrint(kind, double, V0, b));
                    if says {
                        self.put(a64::vfrint(Whole::Said, double, V2, b));
                    }
                    self.put(a64::fmax_across(double, V2, V0));
                    self.put(a64::fcmp(double, V2, V2));
                    self.bail_if_unordered(at, n);
                    self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
                } else {
                    let b = self.fsrc(ins.rm, if double { FpSize::D } else { FpSize::S });
                    self.put(a64::frint(kind, double, V0, b));
                    if says {
                        self.put(a64::frint(Whole::Said, double, V2, b));
                    }
                    self.put(a64::fcmp(double, V0, V0));
                    self.bail_if_unordered(at, n);
                    self.merge_low(double, reg, v, V0);
                }
            }
            // ADDSUBPD and ADDSUBPS (R272): the even elements of the operand are
            // taken off and the odd ones added. The sign of the even ones is
            // turned and all are added: a difference is the sum with the other
            // sign, and no element is computed that x86 does not compute. (What
            // is not a number would come out with the wrong sign: it is the
            // interpreter's, as in the arithmetic.)
            0x1d0 => {
                let double = pre == 1;
                let b = self.fsrc(ins.rm, FpSize::Q);
                if double {
                    self.put(a64::movz(true, T0, 0x8000, 48));
                    self.put(a64::fmov_to_fp(true, V2, T0));
                } else {
                    self.put(a64::movz(true, T0, 0x8000, 16));
                    self.put(a64::dup_from(Lane::D, V2, T0));
                }
                self.put(a64::vlogic(VLogic::Eor, V2, V2, b));
                if self.run.is_some() {
                    self.put(a64::vfp(double, Fp::Add, reg, v, V2));
                } else {
                    self.put(a64::vfp(double, Fp::Add, V0, v, V2));
                    self.put(a64::fmax_across(double, V2, V0));
                    self.put(a64::fcmp(double, V2, V2));
                    self.bail_if_unordered(at, n);
                    self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
                }
            }
            // HADDPD and HADDPS (R272): the sums of neighbours, the first
            // source's and then the operand's.
            0x17c => {
                let double = pre == 1;
                let b = self.fsrc(ins.rm, FpSize::Q);
                if self.run.is_some() {
                    self.put(a64::vfaddp(double, reg, v, b));
                } else {
                    self.put(a64::vfaddp(double, V0, v, b));
                    self.put(a64::fmax_across(double, V2, V0));
                    self.put(a64::fcmp(double, V2, V2));
                    self.bail_if_unordered(at, n);
                    self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
                }
            }
            // PACKSSWB, PACKSSDW, PACKUSWB, PACKUSDW (R272): each element of
            // the first source and then of the operand as one of half the
            // width, what does not fit the nearest that does.
            0x163 | 0x167 | 0x16b | 0x22b => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                let unsigned = matches!(ins.op, 0x167 | 0x22b);
                let lane = if matches!(ins.op, 0x163 | 0x167) { Lane::B } else { Lane::H };
                self.put(a64::narrow(unsigned, false, lane, V0, v));
                self.put(a64::narrow(unsigned, true, lane, V0, b));
                self.put(a64::vlogic(VLogic::Orr, reg, V0, V0));
            }
            // A single to a double (F3h) and a double to a single. Not tested, as
            // the packed ones are not (R305).
            0x15a => {
                let to_double = pre == 2;
                let b = self.fsrc(ins.rm, if to_double { FpSize::S } else { FpSize::D });
                self.put(a64::fcvt(to_double, V0, b));
                self.merge_low(to_double, reg, v, V0);
            }
            // PABSB, PABSW, PABSD (R129): of the operand, into the register.
            0x21c..=0x21e => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.put(a64::vabs(lane_of(ins.op - 0x21c), reg, b));
            }
            // PMOVMSKB: the top bit of each of the sixteen bytes, as sixteen bits of a
            // general register.
            0x1d7 => {
                written = None;
                let Rm::Reg(s) = ins.rm else { unreachable!() };
                self.mask(reg, s);
            }
            // MOVDDUP (R272): the operand's low double, twice (from memory 64
            // bits are read). MOVSLDUP: its even singles, each twice.
            0x112 if pre == 3 => {
                let b = self.fsrc(ins.rm, FpSize::D);
                self.put(a64::dup_low(Lane::D, reg, b));
            }
            0x112 if pre == 2 => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.put(a64::vec3(V3::Trn1, Lane::S, reg, b, b));
            }
            // MOVLPS and MOVLPD from memory: the lower half, the upper kept.
            0x112 => match ins.rm {
                Rm::Mem { base, index, disp } => {
                    let a = self.address(base, index, disp);
                    self.fmem(FpSize::D, true, V0, a);
                    self.merge_low(true, reg, v, V0);
                }
                // MOVHLPS (R129): the operand's upper half, into the lower.
                Rm::Reg(s) => {
                    self.put(a64::ext(V0, s, s, 8));
                    self.merge_low(true, reg, v, V0);
                }
            },
            // PMULUDQ: the 64-bit products of the lower halves of the two 64-bit
            // elements of each.
            0x1f4 => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.put(a64::xtn_2d(V0, v));
                self.put(a64::xtn_2d(V1, b));
                self.put(a64::umull_2d(reg, V0, V1));
            }
            // PSHUFD: each element of the register is the operand's element that two
            // bits of the constant name.
            0x170 => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.lane(ins, reg, v, b, V0);
            }
            // SHUFPS: two elements of the register named by the constant, then two
            // of the operand. The odd ones of both and the even ones of both are one
            // instruction of the host's.
            // SHUFPD (R204): one element of 64 bits of the first source, then one of
            // the operand, each named by a bit of the constant.
            0x1c6 if pre == 1 => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                let by = ins.imm as u32;
                self.two_doubles(reg, (v, by & 1), (b, by >> 1 & 1));
            }
            0x1c6 => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.shuffle(reg, v, b, ins.imm as u32, V2);
            }
            // The shifts of every element by a constant. By the element's width or
            // more, x86 gives nothing (or, with the sign, the sign everywhere); the
            // host's instruction has no such count.
            0x171..=0x173 => {
                // What is shifted, and where the result goes: the same register,
                // or behind VEX the one vvvv names.
                let Rm::Reg(s) = ins.rm else { unreachable!("a shift of memory was read") };
                let d = if ins.vex { v } else { s };
                written = Some(d);
                self.lane(ins, d, d, s, V0);
            }
            // PSHUFB (R123): each byte of the register is the first source's byte
            // that the low four bits of the operand's byte name, or nothing if that
            // byte's top bit is set. The host's table gives nothing for a number of
            // 16 or more: the bits between are taken out, and the top bit left makes
            // it one.
            0x200 => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.lane(ins, reg, v, b, V0);
            }
            // PINSRD and PINSRQ (R204): a general register or an integer in memory
            // into the element the constant names, the rest the first source's.
            0x322 => {
                let src = self.operand(ins, ins.rm);
                if v != reg {
                    self.put(a64::vlogic(VLogic::Orr, reg, v, v));
                }
                self.put(a64::ins_from(wide, reg, ins.imm as u32 & if wide { 1 } else { 3 }, src));
            }
            // PALIGNR (R123): the first source above the operand, as 32 bytes, moved
            // right by the constant's count of bytes; the lowest 16 are the result.
            0x30f => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                self.lane(ins, reg, v, b, V0);
            }
            // AES's four (R125). A round of x86's is the rows moved, the bytes
            // changed, the columns mixed, then the key; the host's instruction is
            // a key first, then the rows and the bytes. So: the host's with a key
            // of nothing, its mixing of the columns (not in a last round), and
            // the key by an exclusive or. Worked in a register of its own: the
            // operand may be the register written.
            0x2dc..=0x2df => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                let decrypt = ins.op >= 0x2de;
                let last = ins.op & 1 == 1;
                self.put(a64::vlogic(VLogic::Eor, V2, V2, V2));
                self.put(a64::vlogic(VLogic::Orr, V0, v, v));
                self.put(a64::aes(if decrypt { Aes::D } else { Aes::E }, V0, V2));
                if !last {
                    self.put(a64::aes(if decrypt { Aes::Imc } else { Aes::Mc }, V0, V0));
                }
                self.put(a64::vlogic(VLogic::Eor, reg, V0, b));
            }
            // PCLMULQDQ (R125): the product, as polynomials, of one half of the
            // first source (the constant's bit 0 says which) and one of the
            // operand (bit 4). The host multiplies the lower halves or the upper;
            // for unlike halves one is moved down first.
            0x344 => {
                let b = self.fsrc(ins.rm, FpSize::Q);
                match (ins.imm & 1 != 0, ins.imm & 0x10 != 0) {
                    (false, false) => self.put(a64::pmull(false, reg, v, b)),
                    (true, true) => self.put(a64::pmull(true, reg, v, b)),
                    (true, false) => {
                        self.put(a64::ext(V0, v, v, 8));
                        self.put(a64::pmull(false, reg, V0, b));
                    }
                    (false, true) => {
                        self.put(a64::ext(V0, b, b, 8));
                        self.put(a64::pmull(false, reg, v, V0));
                    }
                }
            }
            _ => unreachable!("an SSE opcode that is read and not translated"),
        }
        // Behind VEX the upper half of the register written is zero after (R123):
        // it is in the CPU's own record, which blocks do not otherwise look at.
        // (R290: once a register in a block, until an instruction of 256 bits
        // writes it; nothing else writes the record before the block is left.)
        if let (true, Some(d)) = (ins.vex, written) {
            if self.run.is_some() {
                // (Nothing is in the record in a run, R301.)
                let k = self.keep(d);
                self.put(a64::movi_16b(k, 0));
                self.upper_put(d);
                self.vex = false;
                if sse_spends_flags(ins.op, ins.imm) {
                    self.flags = None;
                }
                return;
            }
            if self.nothing >> d & 1 == 0 {
                let upper = offset_of!(Cpu, ymm) as u32 + 16 * d as u32;
                self.put(a64::mem_imm(Size::X, Op::Store, a64::ZR, CPU, upper));
                self.put(a64::mem_imm(Size::X, Op::Store, a64::ZR, CPU, upper + 8));
                self.nothing |= 1 << d;
            }
            self.kept[d as usize] = None;
        }
        self.vex = false;
        if sse_spends_flags(ins.op, ins.imm) {
            self.flags = None;
        }
    }

    /// MUL (unsigned) and IMUL with one operand: the A register by `b`, the product's
    /// lower half to the A register and its upper half to the D register.
    fn mul_wide(&mut self, signed: bool, wide: bool, b: u8) {
        self.record(if signed { REC_IMUL } else { REC_MUL }, if wide { 64 } else { 32 }, 0, Some(b));
        if wide {
            self.put(a64::mulh(signed, T4, 0, b));
            self.put(a64::mul(true, T5, 0, b));
            self.put(a64::mov(true, 0, T5));
            self.put(a64::mov(true, 2, T4));
        } else {
            self.put(a64::mull(signed, T4, 0, b));
            self.put(a64::mov(false, 0, T4));
            self.put(a64::lsr(true, 2, T4, 32));
        }
        self.flags = None;
        // MUL's CF and OF are "the upper half is not zero": a jump on them is
        // answered by the D register compared with nothing (R075).
        if !signed {
            self.put(a64::arith_imm(true, true, true, a64::ZR, 2, 0, false));
            self.flags = Some(HostFlags::HighHalf);
        }
    }

    /// DIV (unsigned) and IDIV: the D and A registers together by `b`, the quotient
    /// to the A register and the remainder to the D register. Where x86 would fault
    /// (a divisor of zero, a quotient that does not fit), and where the dividend's
    /// upper half is not just the lower's extension so that the host's division
    /// cannot take it, the instruction is left to the interpreter.
    fn div_wide(&mut self, signed: bool, wide: bool, b: u8, at: u64, n: usize) {
        let mut out = Vec::new();
        let mut jump = |e: &mut Emit, word: u32| {
            out.push(e.w.len());
            e.put(word);
        };
        if wide {
            jump(self, a64::cbz(true, false, b, 0));
            if signed {
                // The upper half must be the lower's sign, and the divisor not -1
                // (the one quotient of 64 bits by 64 that does not fit is by -1).
                self.put(a64::cmp_asr(2, 0, 63));
                jump(self, a64::b_cond(Cond::Ne, 0));
                self.put(a64::arith_imm(true, false, true, a64::ZR, b, 1, false));
                jump(self, a64::b_cond(Cond::Eq, 0));
            } else {
                jump(self, a64::cbz(true, true, 2, 0));
            }
            self.put(a64::div(true, signed, T4, 0, b));
            self.put(a64::msub(true, T5, T4, b, 0));
            self.put(a64::mov(true, 0, T4));
            self.put(a64::mov(true, 2, T5));
        } else {
            // EDX:EAX as one 64-bit number in T4, the divisor as 64 bits in T1.
            self.put(a64::mov(false, T5, 0));
            self.put(a64::orr_lsl(T4, T5, 2, 32));
            self.put(if signed { a64::sxt(true, T1, b, 32) } else { a64::mov(false, T1, b) });
            jump(self, a64::cbz(true, false, T1, 0));
            self.put(a64::div(true, signed, T2, T4, T1));
            // The quotient must fit 32 bits.
            if signed {
                self.put(a64::sxt(true, T3, T2, 32));
                self.put(a64::arith(true, true, true, a64::ZR, T3, T2, 0));
                jump(self, a64::b_cond(Cond::Ne, 0));
            } else {
                self.put(a64::lsr(true, T3, T2, 32));
                jump(self, a64::cbz(true, true, T3, 0));
            }
            self.put(a64::msub(true, T3, T2, T1, T4));
            self.put(a64::mov(false, 0, T2));
            self.put(a64::mov(false, 2, T3));
        }
        self.bail(&out, at, n);
        // The tests above used the host's flags.
        self.flags = None;
    }

    /// Is this a byte register that is the second byte of a register (AH, CH, DH,
    /// BH)? Then it is the register four numbers lower, from bit 8.
    fn high(ins: &Ins, r: u8) -> bool {
        ins.size == 8 && !ins.rex && (4..8).contains(&r)
    }

    /// The register that holds an 8 or 16-bit register's value in its low bits (what
    /// is above them is not to be used): the register itself, or for AH and its like
    /// the byte brought down into `to`.
    fn small(&mut self, ins: &Ins, r: u8, to: u8) -> u8 {
        if Self::high(ins, r) {
            self.put(a64::ubfx(to, r - 4, 8, 8));
            to
        } else {
            r
        }
    }

    /// Writes the low bits of `from` to an 8 or 16-bit register, leaving the rest of
    /// it.
    fn set_small(&mut self, ins: &Ins, r: u8, from: u8) {
        if Self::high(ins, r) {
            self.put(a64::bfi(r - 4, from, 8, 8));
        } else {
            self.put(a64::bfi(r, from, 0, ins.size));
        }
    }

    /// One of ADD, OR, AND, SUB, XOR, CMP or TEST (8) on operands of 8 or 16 bits:
    /// `dst` and the register `src`, whose low bits are the operand. The host's flags
    /// are those of the same operation on the operands moved to the top of a 32-bit
    /// register, where the carry out and the overflow are the small operation's.
    fn alu_small(&mut self, kind: u8, ins: &Ins, dst: Rm, src: u8) {
        let bits = ins.size;
        let up = 32 - bits;
        let small = if bits == 8 { Size::B } else { Size::H };
        let (a, at) = match dst {
            Rm::Reg(d) => (self.small(ins, d, T2), None),
            Rm::Mem { base, index, disp } => {
                let at = self.address(base, index, disp);
                self.mem(small, Op::Load, T2, at);
                (T2, Some(at))
            }
        };
        let keeps = !matches!(kind, 7 | 8);
        let arith = matches!(kind, 0 | 5 | 7);
        if arith {
            // Both at the top, by two moves the host makes side by side (not the
            // second moved by the ADDS or SUBS itself, whose shifted operand is
            // slower than the move it saves: R197).
            let sub = kind != 0;
            self.put(a64::lsl(false, T4, a, up));
            self.put(a64::lsl(false, T5, src, up));
            self.put(a64::arith(false, sub, true, T4, T4, T5, 0));
            if keeps {
                self.put(a64::lsr(false, T4, T4, up));
            }
            self.flags = Some(if sub { HostFlags::Sub } else { HostFlags::Add });
        } else {
            let op = match kind {
                1 => Logic::Orr,
                6 => Logic::Eor,
                _ => Logic::And,
            };
            self.put(a64::logic(false, op, T4, a, src));
            // Its flags: nought and the result moved to the top added, N and Z the
            // result's, C and V nought, as ANDS leaves them (R197).
            self.put(a64::arith(false, false, true, a64::ZR, a64::ZR, T4, up));
            self.flags = Some(HostFlags::Logic);
        }
        // To memory: the store first, then the record (the old value is still in T2).
        // To a register: the record first, since the register is an operand.
        let kind_of = match kind {
            0 => REC_ADD,
            5 | 7 => REC_SUB,
            _ => REC_LOGIC,
        };
        let (rec_a, rec_b) = if arith { (a, Some(src)) } else { (T4, None) };
        match (dst, at) {
            (_, Some(at)) => {
                if keeps {
                    self.mem(small, Op::Store, T4, at);
                }
                self.record(kind_of, bits, rec_a, rec_b);
            }
            (Rm::Reg(d), None) => {
                self.record(kind_of, bits, rec_a, rec_b);
                if keeps {
                    self.set_small(ins, d, T4);
                }
            }
            _ => unreachable!(),
        }
    }

    /// CMP of an operand of 8 or 16 bits and a constant `compares_wide` allows
    /// (R210): the operand with its sign carried up to 32 bits, and the host's CMP
    /// of it and the constant (CMN of the constant turned over, if it is below
    /// nothing: the same flags). The record is of the operand and the constant, as
    /// `alu_small` writes it.
    fn compare_small(&mut self, ins: &Ins) {
        let bits = ins.size;
        let (a, signed) = match ins.rm {
            Rm::Reg(d) => {
                let a = self.small(ins, d, T2);
                self.put(a64::sxt(false, T4, a, bits));
                (a, T4)
            }
            Rm::Mem { base, index, disp } => {
                let small = if bits == 8 { Size::B } else { Size::H };
                let at = self.place(base, index, disp, small as u32);
                self.mem_at(small, Op::LoadSigned, T2, at);
                (T2, T2)
            }
        };
        self.put(a64::arith_imm(false, ins.imm >= 0, true, a64::ZR, signed, ins.imm.unsigned_abs() as u32, false));
        self.flags = Some(HostFlags::SubWide);
        if !self.skip {
            self.constant(T3, ins.imm as u64);
            self.record(REC_SUB, bits, a, Some(T3));
        }
    }

    /// One of ADD, OR, AND, SUB, XOR, CMP (by its number among the opcodes 00h to
    /// 3Fh) or TEST (8), of `dst` and the register `src`, with its flags.
    fn alu(&mut self, kind: u8, ins: &Ins, dst: Rm, src: u8) {
        if ins.size < 32 {
            return self.alu_small(kind, ins, dst, src);
        }
        let wide = ins.size == 64;
        let bits = ins.size;
        // The value worked on is the register itself, or memory read into T2; the
        // result goes to the register, or to T0 and from there to memory.
        let (a, to, at) = match dst {
            Rm::Reg(d) => (d, d, None),
            // With LOCK (R323): the host's one act on memory, which gives what was
            // there into T2. The flags and the record are made of that and the
            // operand as of a register's old value, and nothing is stored after.
            // (An address may have T1 and T5; the operand is the guest's register
            // or T3.) A fault is at the one instruction, with nothing changed.
            Rm::Mem { .. } if ins.lock => {
                self.host_address(dst);
                let (what, by) = match kind {
                    0 => (Atomic::Add, src),
                    1 => (Atomic::Set, src),
                    6 => (Atomic::Eor, src),
                    5 => {
                        self.put(a64::arith(wide, true, false, T0, a64::ZR, src, 0));
                        (Atomic::Add, T0)
                    }
                    4 => {
                        self.put(a64::mvn(wide, T0, src));
                        (Atomic::Clear, T0)
                    }
                    _ => unreachable!("the arithmetic that LOCK is read before"),
                };
                self.put(a64::atomic(wide, what, by, T2, T1));
                (T2, T0, None)
            }
            Rm::Mem { base, index, disp } => {
                let at = self.place(base, index, disp, size(bits) as u32);
                self.mem_at(size(bits), Op::Load, T2, at);
                (T2, T0, Some(at))
            }
        };
        let keeps = !matches!(kind, 7 | 8);
        match kind {
            2 | 3 => {
                // ADC and SBB. The carry as the host's flags say it (the caller has
                // seen that they do) goes into T4 as a number, for the record, and
                // from there into the host's carry as ADCS or SBCS wants it: x86's
                // for an addition, its opposite for a subtraction.
                let sub = kind == 3;
                self.carry_in();
                if at.is_none() {
                    self.record_carry(sub, bits, a, src);
                }
                if sub {
                    self.put(a64::arith(true, true, true, a64::ZR, a64::ZR, T4, 0));
                } else {
                    self.put(a64::arith_imm(false, true, true, a64::ZR, T4, 1, false));
                }
                self.put(a64::with_carry(wide, sub, to, a, src));
                self.flags = Some(if sub { HostFlags::Sub } else { HostFlags::Add });
            }
            0 | 5 | 7 => {
                let sub = kind != 0;
                // A register's old value is recorded before it is written over.
                if at.is_none() {
                    self.record(if sub { REC_SUB } else { REC_ADD }, bits, a, Some(src));
                }
                self.put(a64::arith(wide, sub, true, if keeps { to } else { a64::ZR }, a, src, 0));
                self.flags = Some(if sub { HostFlags::Sub } else { HostFlags::Add });
            }
            4 => self.put(a64::logic(wide, Logic::Ands, to, a, src)),
            8 => self.put(a64::logic(wide, Logic::Ands, if self.skip { a64::ZR } else { REC_A }, a, src)),
            _ => {
                self.put(a64::logic(wide, if kind == 1 { Logic::Orr } else { Logic::Eor }, to, a, src));
                // The host has no OR or XOR that sets its flags: a test of the result,
                // where the flags are asked for.
                if self.host {
                    self.put(a64::logic(wide, Logic::Ands, a64::ZR, to, to));
                }
            }
        }
        if let Some(at) = at {
            if keeps {
                self.mem_at(size(bits), Op::Store, to, at);
            }
            // Memory's old value is still in T2: recorded when the store is done.
            if matches!(kind, 2 | 3) {
                self.record_carry(kind == 3, bits, T2, src);
            }
            if matches!(kind, 0 | 5 | 7) {
                self.record(if kind == 0 { REC_ADD } else { REC_SUB }, bits, T2, Some(src));
            }
        }
        if matches!(kind, 1 | 4 | 6 | 8) {
            if !self.skip {
                if kind != 8 {
                    self.put(a64::mov(true, REC_A, to));
                }
                self.put(a64::movz(true, REC_KIND, (REC_LOGIC << 8 | bits as u64) as u16, 0));
            }
            self.flags = Some(HostFlags::Logic);
        }
    }

    /// A way out to a constant address, after `n` instructions of this block: a jump
    /// that goes at first to the code after it, which leaves for Rust saying which
    /// jump it was; Rust rewrites the jump to go to the block at that address once
    /// there is one, and from then on this is one jump.
    fn leave(&mut self, rip: u64, n: usize) {
        self.ran(n as u32);
        self.leave_counted(rip);
    }

    /// The same, the block's instructions having been counted already. Only the
    /// branch is written here; what it goes to until it is joined is written after
    /// the block's end (`hand_over`). Joined, the branch is all that is run, and the
    /// code that runs lies together (R072: the seven instructions that hand the
    /// address over stood after every branch, never run once it was joined, and
    /// the code that ran was spread over three times the memory it needed).
    /// Whoever keeps the block writes that part away from every block's code
    /// (R228: after each block it was half of all the code written).
    fn leave_counted(&mut self, rip: u64) {
        // Whether it goes on to an address after the instruction it leaves (R225):
        // such a way is joined past the look its block begins with.
        let on = rip > self.leaves.unwrap_or(self.now.0);
        self.outs.push((self.w.len(), rip, on));
        self.put(a64::nop());
    }

    /// What an unjoined way out goes to: where it was left from (the branch, which
    /// r64m rewrites to join it), the address, and out.
    ///
    /// `jump`: how many words before the branch a conditional jump is whose way
    /// taken is the branch alone (R195). It is said, for the join, by an
    /// instruction that does nothing (a MOVZ to the zero register) after the ADR.
    ///
    /// `on`: the address is after the instruction that goes there, said by the low
    /// bit of what is left in `left_from` (R225).
    ///
    /// The branch is a `bl`, and where it was left from is made out of x30: this
    /// code may be written far from the branch (R228), further than an ADR says.
    /// x30 holds nothing at a way out.
    fn hand_over(&mut self, branch: usize, rip: u64, jump: Option<usize>, on: bool) {
        let here = self.w.len();
        self.w[branch] = a64::bl((here - branch) as i32);
        self.put(a64::arith_imm(true, true, false, T1, T5, 4 - on as u32, false));
        if let Some(words) = jump.and_then(|w| u16::try_from(w).ok()) {
            self.put(a64::movz(true, a64::ZR, words, 0));
        }
        self.put(a64::mem_imm(Size::X, Op::Store, T1, CPU, offset_of!(Cpu, left_from) as u32));
        self.constant(T0, rip);
        self.out();
    }

    /// What follows a CALL's pushing of its return address `next` (R046): a `bl`
    /// over a landing for that address, which is a way out to it like any other. The
    /// `bl` is for the host's predictor alone: when the guest's RET comes back to
    /// `next`, it goes (by the table) to this landing with a `ret`, and the host has
    /// foreseen that. x30 is written and never read. What is written after this is
    /// the way to the function. The block's instructions are counted before.
    fn call_over_landing(&mut self, next: u64) -> usize {
        let bl = self.w.len();
        self.put(a64::nop());
        self.pads.push((bl as u32, next));
        self.leave_counted(next);
        self.w[bl] = a64::bl((self.w.len() - bl) as i32);
        bl
    }

    /// A way out with RIP in `T0`, which is not known until it is run: nothing to
    /// join. The address is looked up in the table of blocks (R011): its low bits
    /// choose a place, and if the place holds this address the code beside it is gone
    /// to. Else it is the way out to Rust, which fills the place when it has found the
    /// block.
    /// The block's instructions are counted before. `back` for a RET, which goes to
    /// what it finds by the host's `ret`: foreseen if it is the landing after the
    /// `bl` of the CALL it answers.
    fn look_up_t0(&mut self, back: bool) {
        self.lookups.push(self.w.len() as u32);
        self.put(lookup_word(TABLE_BITS));
        self.put(a64::arith(true, false, false, T1, TABLE, T1, 4));
        // The place's address and code, side by side: one load of the pair (R194).
        self.put(a64::ldp_x(T2, T3, T1, 0));
        self.put(a64::arith(true, true, true, a64::ZR, T2, T0, 0));
        self.put(a64::b_cond(Cond::Ne, 2));
        self.put(if back { a64::ret_to(T3) } else { a64::br(T3) });
        let cold = self.w.len();
        self.put(a64::mem_imm(Size::X, Op::Store, a64::ZR, CPU, offset_of!(Cpu, left_from) as u32));
        self.out();
        if self.exits.is_some() {
            self.idle.extend(cold..self.w.len());
        }
    }

    fn out(&mut self) {
        self.put(a64::mem_imm(Size::X, Op::Store, T0, CPU, offset_of!(Cpu, rip) as u32));
        self.put(a64::movz(true, REASON, LEFT_AT_END as u16, 0));
        self.way_out();
    }
}

fn lane_of(n: u16) -> Lane {
    match n {
        0 => Lane::B,
        1 => Lane::H,
        2 => Lane::S,
        _ => Lane::D,
    }
}

fn size(bits: u32) -> Size {
    match bits {
        8 => Size::B,
        16 => Size::H,
        32 => Size::W,
        _ => Size::X,
    }
}

/// Translates the block that begins at `rip`. `None` if its first instruction is not
/// one that is translated. With `exact` every record of the flags is written, whether
/// or not anything can read them.
#[cfg(test)]
pub fn translate(m: &Mem, rip: u64, exact: bool) -> Option<Built> {
    translate_with(m, rip, exact, false, &Refused::default(), &Refused::default(), &mut Spare::default())
}

/// The guest's instructions of which the host has refused an ordered access for
/// its alignment (R271), by their addresses.
pub type Refused = std::collections::HashSet<u64>;

/// The vectors a translation fills, kept from one block to the next (R201): made
/// anew for each block they were most of what making one asked the allocator for,
/// and the largest got pages of its own from the kernel each time. A translation
/// takes them emptied, with the room they have; whoever keeps the block gives
/// back what `Built` held (`Spare::back`).
#[derive(Default)]
pub struct Spare {
    words: Vec<u32>,
    starts: Vec<(u32, u64)>,
    read: Vec<(u64, u64)>,
    pads: Vec<(u32, u64)>,
    lookups: Vec<u32>,
    bails: Vec<(usize, u64, usize)>,
    mends: Vec<Mend>,
    checks: Vec<(usize, usize)>,
    outs: Vec<(usize, u64, bool)>,
    takens: Vec<(usize, usize)>,
    read_before: Read,
    /// The first word of the record of the flags as it is where the block is to
    /// begin (R203), or zero: what a block that begins with a conditional jump
    /// supposes the record to be.
    pub record: u64,
}

impl Spare {
    /// The vectors of a block that has been kept, for the next translation.
    pub fn back(&mut self, words: Vec<u32>, starts: Vec<(u32, u64)>, read: Vec<(u64, u64)>, pads: Vec<(u32, u64)>, lookups: Vec<u32>) {
        (self.words, self.starts, self.read, self.pads, self.lookups) = (words, starts, read, pads, lookups);
    }
}

/// A spare vector taken, emptied, with its room.
fn emptied<T>(v: &mut Vec<T>) -> Vec<T> {
    let mut v = std::mem::take(v);
    v.clear();
    v
}

/// The x87 instruction at `at`, if one is there that a block calls for (ADR 0027):
/// how long it is, and what is read of it here for `cpu::x87_once`, in two words:
/// the instruction, and its operand's place (R325). None with a prefix but the two
/// segments', 66h and REX.
fn x87_read(m: &Mem, at: u64) -> Option<(u64, u64, u64)> {
    let (p, have) = m.code_at(at);
    let b = unsafe { std::slice::from_raw_parts(p, have) };
    let mut i = 0;
    let (mut read, mut rex) = (0u64, 0u64);
    while let Some(&prefix) = b.get(i) {
        // REX counts only where the opcode is next.
        match prefix {
            0x64 => (read, rex) = (read & !(3 << 17) | 1 << 17, 0),
            0x65 => (read, rex) = (read & !(3 << 17) | 2 << 17, 0),
            0x66 => (read, rex) = (read | 1 << 16, 0),
            0x40..=0x4f => rex = prefix as u64,
            _ => break,
        }
        i += 1;
    }
    let op = *b.get(i)?;
    if !(0xd8..=0xdf).contains(&op) {
        return None;
    }
    let modrm = *b.get(i + 1)?;
    read |= op as u64;
    i += 2;
    let (md, rm) = (modrm >> 6, modrm as u64 & 7);
    // No register is 16; the instruction's end, as a base, is 17.
    let (mut base, mut index, mut scale, mut disp) = (16u64, 16u64, 0u64, 0u64);
    if md == 3 {
        // FCMOVcc reads the flags; FCOMI, FUCOMI and their popping forms write
        // them (R322).
        if matches!(op, 0xda | 0xdb) && modrm < 0xe0 {
            read |= 1 << 28;
        }
        if matches!(op, 0xdb | 0xdf) && (0xe8..=0xf7).contains(&modrm) {
            read |= 1 << 29;
        }
    } else {
        let mut wide = md == 2;
        if rm == 4 {
            let sib = *b.get(i)? as u64;
            i += 1;
            index = sib >> 3 & 7 | (rex & 2) << 2;
            if index == 4 {
                index = 16;
            }
            scale = sib >> 6;
            if md == 0 && sib & 7 == 5 {
                wide = true;
            } else {
                base = sib & 7 | (rex & 1) << 3;
            }
        } else if md == 0 && rm == 5 {
            (base, wide) = (17, true);
        } else {
            base = rm | (rex & 1) << 3;
        }
        if wide {
            disp = u32::from_le_bytes(b.get(i..i + 4)?.try_into().unwrap()) as u64;
            i += 4;
        } else if md == 1 {
            disp = *b.get(i)? as i8 as u32 as u64;
            i += 1;
        }
    }
    read |= (i as u64) << 20;
    Some((i as u64, read, disp | base << 32 | index << 37 | scale << 42 | (modrm as u64) << 44))
}

/// How many x87 instructions a block of them has at most (ADR 0027).
const MOST_X87: usize = 8;

/// The same, with the vectors of `spare`; with `ordered`, for a process that has more
/// than one thread: every load and store of the guest's memory keeps x86's order
/// between threads.
pub fn translate_with(m: &Mem, rip: u64, exact: bool, ordered: bool, refused: &Refused, given_up: &Refused, spare: &mut Spare) -> Option<Built> {
    let mut e = Emit { w: emptied(&mut spare.words), memo: &mut spare.read_before, marked: false, kept: [None; KEPT_FOR], indexed: None, keep_next: 0, nothing: 0, numbers: [0; 16], made: None, held: 0, ordered, seg: 0, flags: None, m, rip, exact, skip: false, seen: None, read: emptied(&mut spare.read), later: None, host: true, bails: emptied(&mut spare.bails), mends: emptied(&mut spare.mends), now: (0, 0), run: None, runs: Vec::new(), ins_start: 0, checks: emptied(&mut spare.checks), checked: [None; 16], due: false, strict: strict(), plain: false, refused: false, moves: Vec::new(), addr_from: None, vex: false, pads: emptied(&mut spare.pads), outs: emptied(&mut spare.outs), lookups: emptied(&mut spare.lookups), exits: COUNTING.load(std::sync::atomic::Ordering::Relaxed).then(Vec::new), idle: Vec::new(), leaves: None };
    let mut starts = emptied(&mut spare.starts);
    let mut taken: Vec<Taken> = Vec::new();
    let mut sse = false;
    let mut at = rip;
    // A block begins by looking whether a signal waits for the thread (ADR 0019,
    // point 2): if one does, it is left at once for the interpreter, before its
    // first instruction. A loop that jumps to its own start looks each time round.
    // The look is the block's first word and the first of its two ways in; the
    // second is the word after (R225). What comes to a block by a jump or a call
    // to an address not after itself comes in by the first, and everything else
    // by the second. Whatever goes round for ever in generated code goes back
    // somewhere, or goes through a return or a jump through an operand, which go
    // by the table of blocks: while a signal waits the thread's table has every
    // place empty, and such a block is left by its lookup (R224).
    let mut own_loop = false;
    // The instruction about to be translated is the second of a pair of PUSHes or
    // POPs, or the RET after a POP, and the first did its store or load (R215).
    let mut paired = false;
    // What a chain put off until after its check (R295), the next of it last, and
    // where the block goes on when that is done.
    let mut put_off: Vec<u64> = Vec::new();
    let mut resume = None;
    // No run that pays begins before this many of the block's instructions (R301).
    let mut no_run = 0;
    // The look is one instruction: the count's top bit, which the way in sets from
    // the thread's word and the host's handler sets in a thread it interrupts here.
    e.bails.push((0, rip, 0));
    e.put(a64::tbnz_top(RAN, 0));
    // A block is begun with RSP within the guest's memory (R208).
    e.checked[RSP as usize] = Some(0);
    let entry = if e.exits.is_some() { new_counter() } else { None };
    if let Some(counter) = entry {
        e.count(counter);
    }
    loop {
        // A run's end (R301): the one look at what it made. Its ways out to the
        // interpreter are checks' too: from inside it, what it has written is to be
        // put back.
        if let Some(run) = e.run.take_if(|r| starts.len() == (r.run.first + r.run.many) as usize) {
            let n = starts.len() - 1;
            e.look_at_run(&run, starts[n].1, n);
            let first = run.run.first as usize;
            while e.bails.len() > run.bails {
                let (jump, _, n) = e.bails.pop().unwrap();
                debug_assert!(n >= first);
                e.checks.push((jump, n));
            }
            e.runs.push(run.run);
        }
        if let Some(off) = put_off.pop() {
            at = off;
        } else if let Some(end) = resume.take() {
            at = end;
        }
        let ins = if starts.len() < MOST { e.memo.once(m, at) } else { None };
        // An instruction that names RSP as a register in a way not translated with
        // RSP's register holding the host's address is the interpreter's (R214).
        let stack = ins.as_ref().map_or(Stack::No, stack_use);
        let ins = ins.filter(|_| stack != Stack::Refuse);
        // Not translated, or enough: the block ends before it.
        let Some(ins) = ins else {
            if starts.is_empty() {
                // x87 instructions in a row, each called for (ADR 0027): a block of
                // their own, which the blocks before and after are joined to.
                while starts.len() < MOST_X87 && let Some((len, read, place)) = x87_read(m, at) {
                    let n = starts.len();
                    starts.push((e.w.len() as u32, at));
                    e.begin(at, n);
                    e.constant(T1, at);
                    e.constant(T0, read);
                    e.constant(T2, place);
                    e.put(a64::mem_imm(Size::X, Op::Load, T3, CPU, offset_of!(Cpu, x87_call) as u32));
                    e.put(a64::blr(T3));
                    // Not finished: the interpreter's.
                    e.bails.push((e.w.len(), at, n));
                    e.put(a64::cbz(true, true, T0, 0));
                    at += len;
                }
                if starts.is_empty() {
                    return None;
                }
            }
            e.settle(at, starts.len());
            e.leave(at, starts.len());
            break;
        };
        // A chain (R295): its first instruction has all its code, and the others
        // none, so that a fault is at the first. What it put off comes next.
        if e.run.is_none() && let Some(chain) = e.chain(&ins, at, MOST - starts.len(), refused) {
            let n = starts.len();
            starts.push((e.w.len() as u32, at));
            e.refused = false;
            e.chained(&ins, &chain.ops, at, n);
            starts.extend(chain.ops.iter().map(|&(at, _)| (e.w.len() as u32, at)));
            sse = true;
            put_off = chain.put_off;
            put_off.reverse();
            resume = Some(chain.end);
            continue;
        }
        let before = e.w.len();
        let due_before = e.due;
        e.seg = if ins.op == 0x8d { 0 } else { ins.seg };
        starts.push((e.w.len() as u32, at));
        e.refused = ordered && refused.contains(&at);
        e.begin(at, starts.len() - 1);
        // A run (R301).
        if e.run.is_none() && starts.len() > no_run && run_arithmetic(&ins).is_some() {
            let first = starts.len() - 1;
            let (run, many) = e.run_at(&ins, at, MOST - first, given_up);
            no_run = first + many;
            if let Some(mut run) = run {
                (run.run.first, run.bails) = (first as u16, e.bails.len());
                e.put_aside(&run.run);
                e.run = Some(run);
            }
        }
        let next = at.wrapping_add(ins.len as u64);
        let (bits, reg, field) = (ins.size, ins.reg, ins.reg & 7);
        let (wide, small) = (bits == 64, bits < 32);
        let mut ended = false;
        // Before an instruction that can go on to another block, RSP is known to
        // be within the guest's memory (R208).
        if matches!(ins.op, 0xe9 | 0xeb | 0x70..=0x7f | 0x180..=0x18f) || ins.op == 0xff && field == 4 {
            e.settle(at, starts.len() - 1);
        }
        // An instruction that is read but cannot be translated where it stands (the
        // host's flags do not say what a jump asks; a rotation's flags may be read):
        // the block ends before it and it is the interpreter's.
        let mut not_here = false;
        // The record of the flags is not written by an instruction after which they
        // are dead. (A shift by CL may leave them: if they are dead after it, its own
        // record is not needed either.)
        // (For what a chain put off it is fewer than it was, by the chain's own that
        // come after it: less is then known to be dead, never more.)
        let room = MOST - starts.len();
        let sets = matches!(flags_of(&ins), Flags::All | Flags::Carry) || ins.op == 0xd3 && field >= 4;
        e.host = true;
        e.skip = !e.exact && sets && e.dead(next, host_flags_of(&ins), room);
        if !e.skip {
            e.host = true;
        }
        // Not dead, but read at once by a jump that the host's flags answer, with all
        // that a record needs still in the registers: the jump writes it, where needed.
        let later = e.later.take();
        if !e.exact && !e.skip && room > 0 {
            if let (Some(l), Some(host)) = (later_of(&ins), host_flags_of(&ins)) {
                let jump = e.memo.once(m, next);
                let answered = jump.is_some_and(|j| {
                    matches!(j.op, 0x70..=0x7f | 0x180..=0x18f) && condition(j.op as u8 & 15, host).is_some()
                });
                // Not by an instruction that may write RSP: the check of RSP before
                // the jump leaves for the interpreter, which reads the record (R208).
                let answered = answered && ins.reg != RSP && !matches!(ins.rm, Rm::Reg(RSP));
                if answered {
                    e.settle(at, starts.len() - 1);
                    e.skip = true;
                    e.host = true;
                    e.later = Some(l);
                }
            }
        }
        // A block that begins with a conditional jump, a CMOVcc or a SETcc: the flags
        // it asks are in the record another block left, or in RFLAGS (R203, R260).
        if starts.len() == 1 && !e.exact && matches!(ins.op, 0x70..=0x7f | 0x180..=0x18f | 0x140..=0x14f | 0x190..=0x19f) {
            e.again(spare.record, ins.op as u8 & 15);
        }
        let native = stack == Stack::Native;
        let (reg_rsp, rm_rsp) = if native { names_rsp(&ins) } else { (false, false) };
        if stack == Stack::Between {
            e.stack_value(RSP);
            e.plain = true;
        }
        match ins.op {
            0x01 | 0x09 | 0x11 | 0x19 | 0x21 | 0x29 | 0x31 | 0x39 => {
                let (mut dst, mut src) = (ins.rm, if small { e.small(&ins, reg, T0) } else { reg });
                // CMP with RSP: the number it is, in a register of the block's own.
                if native && reg_rsp {
                    e.stack_value(T3);
                    src = T3;
                } else if native {
                    e.stack_value(T2);
                    dst = Rm::Reg(T2);
                }
                e.alu((ins.op >> 3) as u8, &ins, dst, src);
            }
            0x03 | 0x0b | 0x13 | 0x1b | 0x23 | 0x2b | 0x33 | 0x3b => {
                let (mut dst, mut src) = (Rm::Reg(reg), e.operand(&ins, ins.rm));
                if native && rm_rsp {
                    e.stack_value(T3);
                    src = T3;
                } else if native {
                    e.stack_value(T2);
                    dst = Rm::Reg(T2);
                }
                e.alu((ins.op >> 3) as u8, &ins, dst, src);
            }
            0x85 => {
                let src = if small { e.small(&ins, reg, T0) } else { reg };
                e.alu(8, &ins, ins.rm, src);
            }
            0x81 | 0x83 if native => e.move_stack(field == 5, ins.imm, next),
            0x81 | 0x83 => match ins.rm {
                // ADD, SUB and CMP of a register and a constant the host's instruction
                // can carry, where no record is written here (which would want the
                // constant in a register).
                Rm::Reg(d) if !small && e.skip && matches!(field, 0 | 5 | 7) && (0..4096).contains(&ins.imm) => {
                    let to = if field == 7 { a64::ZR } else { d };
                    e.put(a64::arith_imm(wide, field != 0, true, to, d, ins.imm as u32, false));
                    e.flags = Some(if field == 0 { HostFlags::Add } else { HostFlags::Sub });
                }
                // CMP of 8 or 16 bits and a constant, by the host's own (R210).
                _ if small && field == 7 && compares_wide(ins.imm) => e.compare_small(&ins),
                _ => {
                    // The constant in T3: an address may need T1 and T5, a value T2.
                    e.constant(T3, ins.imm as u64);
                    e.alu(field, &ins, ins.rm, T3);
                }
            },
            0xf7 if field == 0 => {
                e.constant(T3, ins.imm as u64);
                e.alu(8, &ins, ins.rm, T3);
            }
            0xf7 if field == 2 => match ins.rm {
                // NOT: no flags.
                Rm::Reg(d) if small => {
                    let a = e.small(&ins, d, T2);
                    e.put(a64::mvn(false, T4, a));
                    e.set_small(&ins, d, T4);
                }
                Rm::Reg(d) => e.put(a64::mvn(wide, d, d)),
                Rm::Mem { base, index, disp } => {
                    let a = e.address(base, index, disp);
                    e.mem(size(bits), Op::Load, T2, a);
                    e.put(a64::mvn(wide, T4, T2));
                    e.mem(size(bits), Op::Store, T4, a);
                }
            },
            0xf7 if field >= 4 => {
                // MUL, IMUL, DIV, IDIV with one operand.
                let b = e.operand(&ins, ins.rm);
                match field {
                    4 | 5 => e.mul_wide(field == 5, wide, b),
                    _ => e.div_wide(field == 7, wide, b, at, starts.len() - 1),
                }
            }
            0xf7 => {
                // NEG of a register: a subtraction from nothing.
                let Rm::Reg(d) = ins.rm else { unreachable!() };
                e.record(REC_SUB, bits, a64::ZR, Some(d));
                e.put(a64::arith(wide, true, true, d, a64::ZR, d, 0));
                e.flags = Some(HostFlags::Sub);
            }
            0xc1 | 0xd1 if small => {
                // SHL, SHR, SAR of an 8 or 16-bit register by a constant. The count
                // is taken by its low five bits whatever the width: one as large as
                // the register or larger shifts everything out.
                let Rm::Reg(d) = ins.rm else { unreachable!() };
                let n = if ins.op == 0xc1 { ins.imm as u32 & 31 } else { 1 };
                if n != 0 {
                    let kind = if field == 6 { 4 } else { field } as u64;
                    let a = e.small(&ins, d, T2);
                    if !e.skip {
                        e.constant(T1, n as u64);
                    }
                    e.record(REC_SHIFT + kind, bits, a, Some(T1));
                    match kind {
                        4 => e.put(a64::lsl(false, T4, a, n)),
                        5 => {
                            e.put(a64::uxt(T4, a, bits));
                            e.put(a64::lsr(false, T4, T4, n));
                        }
                        _ => {
                            e.put(a64::sxt(false, T4, a, bits));
                            e.put(a64::asr(false, T4, T4, n));
                        }
                    }
                    e.set_small(&ins, d, T4);
                }
                e.flags = None;
            }
            0x1c8..=0x1cf => e.put(a64::rev(wide, reg, reg)),
            0x1a3 | 0x1ab | 0x1b3 | 0x1bb | 0x1ba => {
                // BT, BTS, BTR, BTC of a register: the carry is the bit, and the
                // other flags are left. The host's flags are made to say the carry,
                // for a jump on it; and unless the flags are written over before
                // anything reads the record, the record is told that its carry was
                // given since (R031: before, the instruction was the interpreter's
                // wherever that could not be shown, and `cc1` is full of them).
                let by_constant = ins.op == 0x1ba;
                let what = if by_constant { field & 3 } else { (ins.op >> 3 & 3) as u8 };
                // (Of memory, BT by a constant only, R318: the operand in T0,
                // which is where the bit is put.)
                let d = match ins.rm {
                    Rm::Reg(d) => d,
                    Rm::Mem { base, index, disp } => {
                        debug_assert!(by_constant && what == 0);
                        let at = e.place(base, index, disp, size(bits) as u32);
                        e.mem_at(size(bits), Op::Load, T0, at);
                        T0
                    }
                };
                let dead = !e.exact && e.dead(next, Some(HostFlags::Bit), room);
                // The bit, alone, in T0; and for the three that change it, a one at
                // its place in T1.
                if by_constant {
                    let n = ins.imm as u32 & (bits - 1);
                    e.put(a64::ubfx(T0, d, n, 1));
                    if what != 0 {
                        e.constant(T1, 1 << n);
                    }
                } else {
                    // (A shift by a register takes its count by the width.)
                    e.put(a64::shift_reg(wide, Shift::Lsr, T0, d, reg));
                    e.put(a64::ubfx(T0, T0, 0, 1));
                    if what != 0 {
                        e.put(a64::movz(true, T1, 1, 0));
                        e.put(a64::shift_reg(wide, Shift::Lsl, T1, T1, reg));
                    }
                }
                if !dead {
                    // No record is "the flags as RFLAGS has them"; then, above the
                    // kind, "the carry was given" and the bit.
                    e.put(a64::arith_imm(true, true, true, a64::ZR, REC_KIND, 0, false));
                    e.put(a64::movz(true, T2, (REC_KEEP << 8) as u16, 0));
                    e.put(a64::csel(true, REC_KIND, T2, REC_KIND, Cond::Eq));
                    e.put(a64::movz(true, T2, 1, 0));
                    e.put(a64::bfi(REC_KIND, T2, REC_CARRY_GIVEN.trailing_zeros(), 1));
                    e.put(a64::bfi(REC_KIND, T0, REC_CARRY_GIVEN.trailing_zeros() + 1, 1));
                }
                // Nothing less the bit: a borrow, the host's carry clear, where the
                // bit is set.
                e.put(a64::arith(true, true, true, a64::ZR, a64::ZR, T0, 0));
                match what {
                    0 => {}
                    // Set; cleared (set, then turned over); turned over.
                    1 => e.put(a64::logic(wide, Logic::Orr, d, d, T1)),
                    2 => {
                        e.put(a64::logic(wide, Logic::Orr, d, d, T1));
                        e.put(a64::logic(wide, Logic::Eor, d, d, T1));
                    }
                    _ => e.put(a64::logic(wide, Logic::Eor, d, d, T1)),
                }
                e.flags = Some(HostFlags::Bit);
            }
            // (R274.) A shift of memory by a constant: memory in T2, what is made
            // of it in T0 and from there to memory, and then the record, of what
            // was shifted and by how much (as the arithmetic to memory has it:
            // the store may fault, and then nothing is to have been done).
            0xc1 | 0xd1 if matches!(ins.rm, Rm::Mem { .. }) => {
                let Rm::Mem { base, index, disp } = ins.rm else { unreachable!() };
                let n = if ins.op == 0xc1 { ins.imm as u32 & (bits - 1) } else { 1 };
                let kind = if field == 6 { 4 } else { field } as u64;
                let at = e.place(base, index, disp, size(bits) as u32);
                e.mem_at(size(bits), Op::Load, T2, at);
                e.put(match kind {
                    4 => a64::lsl(wide, T0, T2, n),
                    5 => a64::lsr(wide, T0, T2, n),
                    _ => a64::asr(wide, T0, T2, n),
                });
                e.mem_at(size(bits), Op::Store, T0, at);
                if !e.skip {
                    e.constant(T3, n as u64);
                }
                e.record(REC_SHIFT + kind, bits, T2, Some(T3));
                e.put(a64::logic(wide, Logic::Ands, a64::ZR, T0, T0));
                e.flags = Some(HostFlags::ZeroSign);
            }
            0xc1 | 0xd1 | 0xd3 => {
                let Rm::Reg(d) = ins.rm else { unreachable!() };
                let by_cl = ins.op == 0xd3;
                let n = if ins.op == 0xc1 { ins.imm as u32 & (bits - 1) } else { 1 };
                if field < 2 && !e.dead(next, None, room) {
                    // ROL and ROR whose flags may be read (R284): the carry is the
                    // bit that came round, and by one or by CL the overflow is what
                    // the operand's ends make it (the top and the one below it to
                    // the left, the top and the lowest to the right: at every count
                    // what a count of one would give, as the interpreter has it);
                    // the other flags are left. So the record is told, above its
                    // kind, that its carry and its overflow were given since, as a
                    // bit test tells it of the carry (R031). By nothing, nothing; by
                    // a constant larger than one the overflow is left too.
                    let left = field == 0;
                    let says_overflow = by_cl || n == 1;
                    if by_cl || n != 0 {
                        if says_overflow {
                            // The overflow, alone, in T3: of the operand as it was.
                            if left {
                                e.put(a64::lsl(wide, T3, d, 1));
                                e.put(a64::logic(wide, Logic::Eor, T3, T3, d));
                                e.put(a64::ubfx(T3, T3, bits - 1, 1));
                            } else {
                                e.put(a64::lsr(wide, T3, d, bits - 1));
                                e.put(a64::logic(wide, Logic::Eor, T3, T3, d));
                                e.put(a64::ubfx(T3, T3, 0, 1));
                            }
                        }
                        let mut over = None;
                        if by_cl {
                            e.put(a64::ubfx(T1, RCX, 0, if wide { 6 } else { 5 }));
                            if left {
                                // To the left by CL is to the right by its negative.
                                e.put(a64::arith(false, true, false, T4, a64::ZR, RCX, 0));
                                e.put(a64::shift_reg(wide, Shift::Ror, d, d, T4));
                            } else {
                                e.put(a64::shift_reg(wide, Shift::Ror, d, d, RCX));
                            }
                            // By nothing: over what is said of the flags.
                            over = Some(e.w.len());
                            e.put(a64::nop());
                        } else {
                            e.put(a64::ror(wide, d, d, if left { bits - n } else { n }));
                        }
                        // The carry, alone, in T0: the lowest bit of what went to
                        // the left, the top of what went to the right.
                        e.put(a64::ubfx(T0, d, if left { 0 } else { bits - 1 }, 1));
                        // No record is "the flags as RFLAGS has them".
                        e.put(a64::cbz(true, true, REC_KIND, 2));
                        e.put(a64::movz(true, REC_KIND, (REC_KEEP << 8) as u16, 0));
                        let given = REC_CARRY_GIVEN.trailing_zeros();
                        e.put(a64::movz(true, T2, 1, 0));
                        e.put(a64::bfi(REC_KIND, T2, given, 1));
                        e.put(a64::bfi(REC_KIND, T0, given + 1, 1));
                        if says_overflow {
                            e.put(a64::bfi(REC_KIND, T2, given + 2, 1));
                            e.put(a64::bfi(REC_KIND, T3, given + 3, 1));
                        }
                        if let Some(over) = over {
                            e.w[over] = a64::cbz(true, false, T1, (e.w.len() - over) as i32);
                        }
                    } else if !wide {
                        e.put(a64::mov(false, d, d));
                    }
                    e.flags = None;
                } else if field < 2 {
                    // ROL and ROR where their flags are not read.
                    if by_cl && field == 0 {
                        // To the left by CL is to the right by its negative.
                        e.put(a64::arith(false, true, false, T1, a64::ZR, RCX, 0));
                        e.put(a64::shift_reg(wide, Shift::Ror, d, d, T1));
                    } else if by_cl {
                        e.put(a64::shift_reg(wide, Shift::Ror, d, d, RCX));
                    } else if n == 0 {
                        if !wide {
                            e.put(a64::mov(false, d, d));
                        }
                    } else {
                        e.put(a64::ror(wide, d, d, if field == 0 { bits - n } else { n }));
                    }
                } else {
                    // SHL (4, and 6 is the same), SHR, SAR: the flags are a record of
                    // what was shifted and by how much, unless that is by nothing.
                    let kind = if field == 6 { 4 } else { field } as u64;
                    let op = match kind {
                        4 => Shift::Lsl,
                        5 => Shift::Lsr,
                        _ => Shift::Asr,
                    };
                    if by_cl {
                        if !e.skip {
                            e.put(a64::ubfx(T1, RCX, 0, if wide { 6 } else { 5 }));
                            // Over the three instructions of the record.
                            e.put(a64::cbz(true, false, T1, 4));
                            e.record(REC_SHIFT + kind, bits, d, Some(T1));
                        }
                        e.put(a64::shift_reg(wide, op, d, d, RCX));
                    } else if n == 0 {
                        if !wide {
                            e.put(a64::mov(false, d, d));
                        }
                    } else {
                        if !e.skip {
                            e.constant(T1, n as u64);
                        }
                        e.record(REC_SHIFT + kind, bits, d, Some(T1));
                        e.put(match op {
                            Shift::Lsl => a64::lsl(wide, d, d, n),
                            Shift::Lsr => a64::lsr(wide, d, d, n),
                            _ => a64::asr(wide, d, d, n),
                        });
                    }
                    // By a constant that is not zero, a jump after it on zero or
                    // sign is answered by the result tested (R075). Else what a jump
                    // after it asks is not in the host's flags.
                    e.flags = None;
                    if !by_cl && n != 0 {
                        e.put(a64::logic(wide, Logic::Ands, a64::ZR, d, d));
                        e.flags = Some(HostFlags::ZeroSign);
                    }
                }
            }
            0x140..=0x14f | 0x190..=0x19f => {
                // CMOVcc and SETcc, where the host's flags answer the condition.
                match e.flags.and_then(|f| condition(ins.op as u8 & 15, f)) {
                    None => not_here = true,
                    Some(jump) if ins.op < 0x190 => {
                        // The operand is read whatever the condition (and may fault);
                        // a 32-bit register loses its upper half either way.
                        let src = e.operand(&ins, ins.rm);
                        match jump {
                            Jump::If(cond) => e.put(a64::csel(wide, reg, src, reg, cond)),
                            Jump::Always => e.put(a64::mov(wide, reg, src)),
                            Jump::Never if !wide => e.put(a64::mov(false, reg, reg)),
                            Jump::Never => {}
                        }
                    }
                    Some(jump) => {
                        match jump {
                            Jump::If(cond) => e.put(a64::cset(false, T4, cond)),
                            Jump::Always => e.put(a64::movz(false, T4, 1, 0)),
                            Jump::Never => e.put(a64::movz(false, T4, 0, 0)),
                        }
                        match ins.rm {
                            Rm::Reg(d) => e.set_small(&ins, d, T4),
                            Rm::Mem { base, index, disp } => {
                                let a = e.address(base, index, disp);
                                e.mem(Size::B, Op::Store, T4, a);
                            }
                        }
                    }
                }
            }
            0x1af | 0x69 | 0x6b => {
                // IMUL of two operands, or of an operand and a constant, into a
                // register: the lower half of the product. Its flags are a record of
                // the two.
                let b = e.operand(&ins, ins.rm);
                let a = if ins.op == 0x1af {
                    reg
                } else {
                    e.constant(T3, ins.imm as u64);
                    T3
                };
                e.record(REC_IMUL, bits, a, Some(b));
                e.put(a64::mul(wide, reg, a, b));
                e.flags = None;
            }
            0x4f2 => {
                // ANDN (R247): the operand and not vvvv's register, which is the
                // host's BIC. SF and ZF are the result's; the rest are cleared, as
                // the host's carry and overflow are by BICS.
                let src = e.operand(&ins, ins.rm);
                e.put(a64::bics(wide, reg, src, ins.v));
                e.record(REC_SIGN_ZERO, bits, reg, None);
                e.flags = Some(HostFlags::Logic);
            }
            0x4f3 => {
                // BLSR, BLSMSK, BLSI (R247), by ModRM's field, into vvvv's
                // register: the operand and itself less one; or the two apart; or
                // the operand and its negative. The flags are a record of the
                // operand.
                let src = e.operand(&ins, ins.rm);
                e.record([REC_BLSR, REC_BLSMSK, REC_BLSI][field as usize - 1], bits, src, None);
                if field == 3 {
                    e.put(a64::arith(wide, true, false, T1, a64::ZR, src, 0));
                } else {
                    e.put(a64::arith_imm(wide, true, false, T1, src, 1, false));
                }
                // The host's zero and sign are the result's, for a jump after it.
                if field == 2 {
                    e.put(a64::logic(wide, Logic::Eor, ins.v, src, T1));
                    e.put(a64::logic(wide, Logic::Ands, a64::ZR, ins.v, ins.v));
                } else {
                    e.put(a64::logic(wide, Logic::Ands, ins.v, src, T1));
                }
                e.flags = Some(HostFlags::ZeroSign);
            }
            0x4f5 => {
                // BZHI (R247): the operand without its bits from the index up,
                // the index being the low byte of vvvv's register; whole where
                // the index is the operand's size or more (the host's shift
                // would take the index modulo the size). The flags are a record
                // of the result and the index.
                let src = e.operand(&ins, ins.rm);
                e.put(a64::ubfx(T1, ins.v, 0, 8));
                e.put(a64::movn(true, T2, 0, 0));
                e.put(a64::shift_reg(wide, Shift::Lsl, T2, T2, T1));
                e.put(a64::bic(wide, T2, src, T2));
                e.put(a64::arith_imm(true, true, true, a64::ZR, T1, bits, false));
                e.put(a64::csel(wide, reg, T2, src, Cond::Lo));
                e.record(REC_BZHI, bits, reg, Some(T1));
                // The result tested, for a jump after it on zero or sign (as a
                // shift's is: R075).
                e.put(a64::logic(wide, Logic::Ands, a64::ZR, reg, reg));
                e.flags = Some(HostFlags::ZeroSign);
            }
            0x4f6 => {
                // MULX (R247): RDX times the operand, the low half to vvvv's
                // register and then the high half to ModRM's, which is what stays
                // if they are one. No flag is written, and none of the host's.
                let src = e.operand(&ins, ins.rm);
                if wide {
                    e.put(a64::mulh(false, T1, RDX, src));
                    e.put(a64::mul(true, T2, RDX, src));
                    e.put(a64::mov(true, ins.v, T2));
                    e.put(a64::mov(true, reg, T1));
                } else {
                    e.put(a64::mull(false, T1, RDX, src));
                    e.put(a64::mov(false, ins.v, T1));
                    e.put(a64::lsr(true, reg, T1, 32));
                }
            }
            0x4f7 if ins.pre == 0 => {
                // BEXTR (R247): from the bit the low byte of vvvv's register
                // names, as many bits as its second byte says; nothing where the
                // start is past the operand, all that is left where the length
                // is. ZF is the result's; the rest are cleared.
                let src = e.operand(&ins, ins.rm);
                e.put(a64::ubfx(T1, ins.v, 0, 8));
                e.put(a64::ubfx(T2, ins.v, 8, 8));
                e.put(a64::shift_reg(wide, Shift::Lsr, T3, src, T1));
                e.put(a64::arith_imm(true, true, true, a64::ZR, T1, bits, false));
                e.put(a64::csel(wide, T3, T3, a64::ZR, Cond::Lo));
                e.put(a64::movn(true, T4, 0, 0));
                e.put(a64::shift_reg(wide, Shift::Lsl, T4, T4, T2));
                e.put(a64::bic(wide, T4, T3, T4));
                e.put(a64::arith_imm(true, true, true, a64::ZR, T2, bits, false));
                e.put(a64::csel(wide, reg, T4, T3, Cond::Lo));
                e.record(REC_ZERO, bits, reg, None);
                e.flags = None;
            }
            0x4f7 => {
                // SHLX, SARX, SHRX (R247), by 66h, F3h, F2h: by the count in
                // vvvv's register, cut to the operand's size as the host's shift
                // by a register cuts it. No flag is written.
                let src = e.operand(&ins, ins.rm);
                let op = [Shift::Lsl, Shift::Asr, Shift::Lsr][ins.pre as usize - 1];
                e.put(a64::shift_reg(wide, op, reg, src, ins.v));
            }
            0x5f0 => {
                // RORX (R247): turned right by the byte's count. No flag is written.
                let src = e.operand(&ins, ins.rm);
                let n = ins.imm as u32 & (bits - 1);
                e.put(if n == 0 { a64::mov(wide, reg, src) } else { a64::ror(wide, reg, src, n) });
            }
            0x1b8 => {
                // POPCNT (R269): the bits set in each byte, and the bytes' sum. ZF
                // is the count's; the rest are cleared.
                let src = e.operand(&ins, ins.rm);
                e.put(a64::fmov_to_fp(wide, V0, src));
                e.put(a64::cnt_8b(V0, V0));
                e.put(a64::addv_8b(V0, V0));
                e.put(a64::umov_b(reg, V0, 0));
                e.record(REC_ZERO, bits, reg, None);
                e.flags = None;
            }
            0x1bc | 0x1bd if ins.pre == 2 => {
                // TZCNT and LZCNT (R240): the zeros below the lowest set bit, or
                // above the highest; of a zero the operand's size, which is what
                // CLZ gives. The flags are a record of the operand.
                let src = e.operand(&ins, ins.rm);
                e.record(if ins.op == 0x1bc { REC_TZCNT } else { REC_LZCNT }, bits, src, None);
                if ins.op == 0x1bc {
                    e.put(a64::rbit(wide, T1, src));
                    e.put(a64::clz(wide, reg, T1));
                } else {
                    e.put(a64::clz(wide, reg, src));
                }
                e.flags = None;
            }
            0x1bc | 0x1bd => {
                // BSF and BSR: of a zero the register is left as it was; the flags are
                // a record of the operand.
                let src = e.operand(&ins, ins.rm);
                e.record(if ins.op == 0x1bc { REC_BSF } else { REC_BSR }, bits, src, None);
                if ins.op == 0x1bc {
                    e.put(a64::cbz(wide, false, src, 3));
                    e.put(a64::rbit(wide, T1, src));
                    e.put(a64::clz(wide, reg, T1));
                } else {
                    e.put(a64::cbz(wide, false, src, 4));
                    e.put(a64::clz(wide, T1, src));
                    e.put(a64::movz(true, T2, bits as u16 - 1, 0));
                    e.put(a64::arith(wide, true, false, reg, T2, T1, 0));
                }
                e.flags = None;
            }
            // MOV to and from RSP (R214): the base put on, or taken off.
            0x89 if native => match ins.rm {
                Rm::Reg(_) if rm_rsp => e.put(a64::arith(true, false, false, RSP, reg, BASE, 0)),
                Rm::Reg(d) => e.stack_value(d),
                Rm::Mem { base, index, disp } => {
                    e.stack_value(T0);
                    let a = e.place(base, index, disp, 3);
                    e.mem_at(Size::X, Op::Store, T0, a);
                }
            },
            0x8b if native => match ins.rm {
                Rm::Reg(_) if rm_rsp => e.stack_value(reg),
                Rm::Reg(s) => e.put(a64::arith(true, false, false, RSP, s, BASE, 0)),
                // (Read first: nothing is changed if it cannot be.)
                Rm::Mem { base, index, disp } => {
                    let a = e.place(base, index, disp, 3);
                    e.mem_at(Size::X, Op::Load, T0, a);
                    e.put(a64::arith(true, false, false, RSP, T0, BASE, 0));
                }
            },
            0x89 => {
                let src = if small { e.small(&ins, reg, T0) } else { reg };
                match ins.rm {
                    Rm::Reg(d) if small => e.set_small(&ins, d, src),
                    Rm::Reg(d) => e.put(a64::mov(wide, d, src)),
                    Rm::Mem { base, index, disp } => {
                        let a = e.place(base, index, disp, size(bits) as u32);
                        e.mem_at(size(bits), Op::Store, src, a);
                    }
                }
            }
            // MOVBE (R278): read first, so that nothing is changed if it cannot
            // be; the bytes turned by the host's instruction, as BSWAP's are.
            0x138 => {
                let Rm::Mem { base, index, disp } = ins.rm else { unreachable!() };
                let a = e.place(base, index, disp, size(bits) as u32);
                e.mem_at(size(bits), Op::Load, T0, a);
                e.put(a64::rev(wide, reg, T0));
            }
            0x13a => {
                let Rm::Mem { base, index, disp } = ins.rm else { unreachable!() };
                e.put(a64::rev(wide, T0, reg));
                let a = e.place(base, index, disp, size(bits) as u32);
                e.mem_at(size(bits), Op::Store, T0, a);
            }
            0x8b if small => {
                let src = e.operand(&ins, ins.rm);
                e.set_small(&ins, reg, src);
            }
            0x8b => match ins.rm {
                Rm::Reg(s) => e.put(a64::mov(wide, reg, s)),
                Rm::Mem { base, index, disp } => {
                    let a = e.place(base, index, disp, size(bits) as u32);
                    e.mem_at(size(bits), Op::Load, reg, a);
                }
            },
            0x8d => {
                let Rm::Mem { base, index, disp } = ins.rm else { unreachable!() };
                let by_rsp = base == Some(RSP) && index.is_none() && disp.unsigned_abs() < 4096 && !e.plain;
                if native && by_rsp {
                    // LEA into RSP from RSP: its register moved.
                    e.put(a64::arith_imm(true, disp < 0, false, RSP, RSP, disp.unsigned_abs() as u32, false));
                } else if native {
                    let a = e.address(base, index, disp);
                    e.put(a64::arith(true, false, false, RSP, a, BASE, 0));
                } else if by_rsp && wide {
                    // From RSP into another: the number, and the constant.
                    e.stack_value(reg);
                    if disp != 0 {
                        e.put(a64::arith_imm(true, disp < 0, false, reg, reg, disp.unsigned_abs() as u32, false));
                    }
                } else if e.seg == 0 {
                    e.lea(wide, reg, base, index, disp);
                } else {
                    let a = e.address(base, index, disp);
                    e.put(a64::mov(wide, reg, a));
                }
            }
            0xc7 => match ins.rm {
                Rm::Reg(d) if small => {
                    e.constant(T3, ins.imm as u64);
                    e.set_small(&ins, d, T3);
                }
                Rm::Reg(d) => e.constant(d, if wide { ins.imm as u64 } else { ins.imm as u32 as u64 }),
                Rm::Mem { base, index, disp } => {
                    e.constant(T3, ins.imm as u64);
                    let a = e.place(base, index, disp, size(bits) as u32);
                    e.mem_at(size(bits), Op::Store, T3, a);
                }
            },
            0xb8..=0xbf => e.constant(reg, if wide { ins.imm as u64 } else { ins.imm as u32 as u64 }),
            0x63 if wide => match ins.rm {
                Rm::Reg(s) => e.put(a64::sxt(true, reg, s, 32)),
                Rm::Mem { base, index, disp } => {
                    let a = e.place(base, index, disp, 2);
                    e.mem_at(Size::W, Op::LoadSigned, reg, a);
                }
            },
            0x63 => {
                let src = e.operand(&ins, ins.rm);
                e.put(a64::mov(false, reg, src));
            }
            0x1b6 | 0x1b7 | 0x1be | 0x1bf => {
                let (from, small) = if ins.op & 1 == 0 { (8, Size::B) } else { (16, Size::H) };
                let signed = ins.op >= 0x1be;
                match ins.rm {
                    // From AH and its like: the second byte of the register four
                    // numbers lower. (There is no REX, so the result is 32 bits.)
                    Rm::Reg(s) if from == 8 && !ins.rex && (4..8).contains(&s) => {
                        e.put(if signed { a64::sbfx(false, reg, s - 4, 8, 8) } else { a64::ubfx(reg, s - 4, 8, 8) });
                    }
                    Rm::Reg(s) if signed => e.put(a64::sxt(wide, reg, s, from)),
                    Rm::Reg(s) => e.put(a64::uxt(reg, s, from)),
                    Rm::Mem { base, index, disp } => {
                        let a = e.place(base, index, disp, small as u32);
                        e.mem_at(small, if signed { Op::LoadSigned } else { Op::Load }, reg, a);
                        // The sign went to all 64 bits; a 32-bit result has none above.
                        if signed && !wide {
                            e.put(a64::mov(false, reg, reg));
                        }
                    }
                }
            }
            // CWDE and CDQE: the A register's lower half, with its sign, to all of it.
            0x98 => e.put(a64::sxt(wide, 0, 0, bits / 2)),
            // CDQ and CQO: the A register's sign to all of the D register.
            0x99 => e.put(a64::asr(wide, 2, 0, bits - 1)),
            // The second of a pair (R215): done by the first.
            0x50..=0x5f if paired => paired = false,
            0x50..=0x57 if reg != RSP && starts.len() < MOST && e.pairs_with(next, false).is_some() => {
                let second = e.pairs_with(next, false).expect("asked");
                e.push_two(reg, second);
                paired = true;
            }
            0x58..=0x5f if starts.len() < MOST && e.pairs_with(next, true).is_some_and(|second| second != reg) => {
                let second = e.pairs_with(next, true).expect("asked");
                e.pop_two(reg, second);
                paired = true;
            }
            0x50..=0x57 | 0x68 | 0x6a => {
                let src = if ins.op < 0x58 && reg == RSP {
                    // PUSH RSP: the number it is.
                    e.stack_value(T0);
                    T0
                } else if ins.op < 0x58 {
                    reg
                } else {
                    e.constant(T0, ins.imm as u64);
                    T0
                };
                e.push(src);
            }
            0x58..=0x5f => e.pop(reg),
            // 90h with no register above it in REX is NOP; with one, XCHG (below).
            0x90 if reg == 0 => {}
            0x11e | 0x11f | 0x118 => {}
            0xc9 => {
                // LEAVE: RSP is RBP, then RBP is popped. What is popped is read
                // first: nothing is changed if it cannot be.
                e.mem(Size::X, Op::Load, T0, 5);
                e.put(a64::arith_imm(true, false, false, RSP, 5, 8, false));
                e.put(a64::arith(true, false, false, RSP, RSP, BASE, 0));
                e.put(a64::mov(true, 5, T0));
            }
            0xff if field < 2 => e.inc_dec(field == 1, bits, ins.rm),
            0xff if field == 6 => match ins.rm {
                Rm::Reg(s) => e.push(s),
                Rm::Mem { base, index, disp } => {
                    let a = e.address(base, index, disp);
                    e.mem(Size::X, Op::Load, T2, a);
                    e.push(T2);
                }
            },
            0xe9 | 0xeb => {
                e.leave(ins.imm as u64, starts.len());
                ended = true;
            }
            0xe8 => {
                e.constant(T0, next);
                e.push(T0);
                e.ran(starts.len() as u32);
                e.call_over_landing(next);
                e.leave_counted(ins.imm as u64);
                ended = true;
            }
            0xff => {
                // Where to: read before anything is pushed (the operand may be found
                // through RSP), and kept in T2 while T0 and T1 push.
                match ins.rm {
                    Rm::Reg(s) => e.put(a64::mov(true, T2, s)),
                    Rm::Mem { base, index, disp } => {
                        let a = e.address(base, index, disp);
                        e.mem(Size::X, Op::Load, T2, a);
                    }
                }
                if field == 2 {
                    e.constant(T0, next);
                    e.push(T0);
                }
                e.put(a64::mov(true, T0, T2));
                e.ran(starts.len() as u32);
                if field == 2 {
                    e.call_over_landing(next);
                }
                e.look_up_t0(false);
                ended = true;
            }
            0xc3 => {
                // (After a POP it was paired with, its address is loaded: R215.)
                if !std::mem::take(&mut paired) {
                    e.pop(T0);
                }
                e.ran(starts.len() as u32);
                e.look_up_t0(true);
                ended = true;
            }
            0x70..=0x7f | 0x180..=0x18f => {
                let n = starts.len();
                let target = ins.imm as u64;
                // The block's instructions are counted once, before the jump, for both
                // its ways (an addition that leaves the host's flags alone).
                match e.flags.and_then(|f| condition(ins.op as u8 & 15, f)) {
                    // The host's flags do not say. (Never where a record was left for
                    // this jump: it was left because they do.)
                    None => {
                        assert!(later.is_none(), "a record left for a jump that reads it, at {at:#x}");
                        not_here = true;
                    }
                    Some(Jump::Always) => {
                        e.ran(n as u32);
                        e.leave_way(target, later);
                    }
                    // The block goes on past the jump (R018): the way taken is written
                    // after the block's end, and the way not taken is the next
                    // instruction, with the host's flags as they are. The record that
                    // was left for the jump is written here if anything on from here
                    // can read it.
                    Some(Jump::If(cond)) if goes_on(!e.exact, rip, target, MOST - n) => {
                        let needed = e.way_needs(target, later);
                        taken.push(Taken { jump: e.w.len(), cond, target, n, later: needed });
                        e.put(a64::nop());
                        if let Some(l) = later {
                            if !e.dead(next, e.flags, MOST - n) {
                                e.write_later(l);
                            }
                        }
                        at = next;
                        continue;
                    }
                    Some(Jump::Never) if goes_on(!e.exact, rip, target, MOST - n) => {
                        // Never taken: on, as if it were not there.
                        if let Some(l) = later {
                            if !e.dead(next, e.flags, MOST - n) {
                                e.write_later(l);
                            }
                        }
                        at = next;
                        continue;
                    }
                    Some(Jump::Never) => {
                        e.ran(n as u32);
                        e.leave_way(next, later);
                    }
                    // Back to this block's own start, with no record to write on the
                    // way: the jump goes there itself, and a loop of one block is one
                    // jump taken a round (R015). Not where each pass through a block
                    // is to be checked.
                    Some(Jump::If(cond)) if target == rip && !e.exact && e.way_needs(target, later).is_none() => {
                        e.ran(n as u32);
                        own_loop = true;
                        e.put(a64::b_cond(cond, -(e.w.len() as i32)));
                        e.leave_way(next, later);
                    }
                    Some(Jump::If(cond)) => {
                        // Over the way out for "not taken" to the one for "taken": the
                        // jump is written when it is known how far that is.
                        e.ran(n as u32);
                        let jump_at = e.w.len();
                        e.put(a64::nop());
                        e.leave_way(next, later);
                        e.w[jump_at] = a64::b_cond(cond, (e.w.len() - jump_at) as i32);
                        e.leave_way(target, later);
                    }
                }
                ended = true;
            }
            0x1b1 => e.compare_and_swap(wide, reg, ins.rm),
            0x87 => match ins.rm {
                Rm::Reg(d) => e.exchange(wide, reg, d),
                _ => e.swap(wide, reg, ins.rm),
            },
            // XCHG of the A register and the opcode's (R204). 90h itself is NOP.
            0x90..=0x97 => e.exchange(wide, 0, reg),
            0xa5 | 0xab if ins.rep => e.repeat(ins.op == 0xa5, bits, at, starts.len() - 1),
            0xa5 | 0xab => e.once(ins.op == 0xa5, bits, at, starts.len() - 1),
            // SHRD by a constant (R123): the register above the one written, as 64 or
            // 128 bits, moved right; the lowest 32 or 64 are the result. Where its
            // flags are read by nothing, as the rotations.
            // And SHLD (R125): the one written above the register, moved right by
            // what is left of the width.
            0x1a4 | 0x1ac => {
                let Rm::Reg(d) = ins.rm else { unreachable!() };
                let by = ins.imm as u32 & (bits - 1);
                if !e.dead(next, None, room) {
                    not_here = true;
                } else {
                    e.put(if ins.op == 0x1ac { a64::extr(wide, d, reg, d, by) } else { a64::extr(wide, d, d, reg, bits - by) });
                    // The host's flags are what they were, which is x86's no more.
                    e.flags = None;
                }
            }
            // VZEROUPPER (R241).
            0x177 if !ins.long => e.vzeroupper(),
            op if is_sse(op) || ins.vex || op >= 0x200 => {
                sse = true;
                e.sse(&ins, at, starts.len() - 1);
            }
            _ => unreachable!("read gave an instruction that is not translated"),
        }
        if e.plain {
            e.plain = false;
            if !not_here {
                e.put(a64::arith(true, false, false, RSP, RSP, BASE, 0));
            }
        }
        // What was asked about the flags before this instruction was written was asked
        // with what `host_flags_of` says it leaves in the host's flags: that must be
        // what it did leave, or a jump after it was reasoned about wrongly.
        if matches!(flags_of(&ins), Flags::All | Flags::Carry) && !not_here {
            // (Where the record was written and nothing was asked, the host's flags
            // may be said to say nothing: what asks them then leaves the block.)
            let unmade = e.flags.is_none() && !e.skip;
            assert!(unmade || e.flags == host_flags_of(&ins), "the host's flags after {:#x} at {at:#x}", ins.op);
        }
        if not_here {
            // Not in the middle of a run (R301: a choice by flags that the host's do
            // not answer): the block is made again without it.
            if let Some(run) = &e.run {
                let run: Refused = starts[run.run.first as usize..].iter().map(|s| s.1).collect();
                return translate_with(m, rip, exact, ordered, refused, &(&run | given_up), spare);
            }
            e.w.truncate(before);
            e.outs.retain(|&(branch, _, _)| branch < before);
            e.lookups.retain(|&at| (at as usize) < before);
            e.bails.retain(|&(jump, _, _)| jump < before);
            e.mends.retain(|m| m.jump < before);
            e.moves.retain(|&(start, _, _)| start < before);
            e.idle.retain(|&word| word < before);
            e.due = due_before;
            if e.checked[RSP as usize].is_some_and(|word| word > before) {
                e.checked[RSP as usize] = None;
            }
            starts.pop();
            if starts.is_empty() {
                return None;
            }
            e.settle(at, starts.len());
            e.leave(at, starts.len());
            break;
        }
        // RSP after it (R208): proved by the instruction's own access, or due.
        if proves_rsp(&ins) {
            e.due = false;
            e.checked[RSP as usize] = Some(e.w.len());
        } else if (ins.reg == RSP || matches!(ins.rm, Rm::Reg(RSP))) && e.w[before..].iter().any(|&w| may_write(w) >> RSP & 1 != 0) {
            // (RSP is written only as an operand, in ModRM or in the opcode, by
            // what does not prove it; `may_write` alone says it of a jump within
            // the instruction's code or of a vector register, by their low bits.)
            e.due = true;
            // ADD and SUB of RSP and a constant: by how much is known.
            if matches!(ins.op, 0x81 | 0x83) && matches!(field, 0 | 5) && wide && matches!(ins.rm, Rm::Reg(RSP)) {
                e.moves.push((before, e.w.len(), if field == 0 { ins.imm } else { ins.imm.wrapping_neg() }));
            }
        }
        at = next;
        if ended {
            break;
        }
    }
    let mut body = e.w.len() as u32;
    // For the count: how many words of each instruction do not run (R217).
    let mut less = vec![0u32; starts.len()];
    for &word in &e.idle {
        less[starts.partition_point(|s| s.0 as usize <= word) - 1] += 1;
    }
    // The ways taken of the jumps the block went on past.
    let mut takens = emptied(&mut spare.takens);
    for way in taken {
        let here = e.w.len();
        e.w[way.jump] = a64::b_cond(way.cond, (here - way.jump) as i32);
        e.count_exit(way.n);
        if let Some(l) = way.later {
            e.write_later(l);
        }
        // (Left by the jump, not by the block's last instruction.)
        e.leaves = Some(starts[way.n - 1].1);
        e.leave(way.target, way.n);
        e.leaves = None;
        // Its way out the branch alone: the jump may go where the branch goes (R195).
        if e.w.len() == here + 1 {
            takens.push((way.jump, here));
        }
    }
    // And the ways out to the interpreter. The first is the look's. Each jump to
    // one goes to a `b` here, which goes on to the way out itself: that is written
    // with what else leaves for r64m, which may be kept far away (R228), further
    // than a conditional jump reaches.
    let mut bails = std::mem::take(&mut e.bails);
    let near = e.w.len();
    for &(jump, _, _) in &bails {
        // The distance goes into bits 5 to 23 of the B.cond (5 to 18 of a test of a
        // bit, the look's or another's, which is never further than that reaches).
        debug_assert!(e.w.len() - jump < 1 << 13);
        e.w[jump] |= ((e.w.len() - jump) as u32 & 0x7_ffff) << 5;
        e.put(a64::nop());
    }
    let mut mends = std::mem::take(&mut e.mends);
    let near_mends = e.w.len();
    for m in &mends {
        e.w[m.jump] |= ((e.w.len() - m.jump) as u32 & 0x7_ffff) << 5;
        e.put(a64::nop());
    }
    // And the checks' ways out (R149): a load from an address no host has, which
    // names the instruction; the handler of faults keeps the address.
    let mut checks = std::mem::take(&mut e.checks);
    for (jump, n) in checks.drain(..) {
        e.w[jump] |= ((e.w.len() - jump) as u32 & 0x7_ffff) << 5;
        e.put(a64::movz(true, T5, n as u16, 0));
        e.put(a64::movk(true, T5, (CHECKED >> 48) as u16, 48));
        e.put(a64::mem_imm(Size::X, Op::Load, a64::ZR, T5, 0));
    }
    spare.checks = checks;
    // From here on, what leaves for r64m.
    let mut away = e.w.len() as u32;
    for (i, (_, at, n)) in bails.drain(..).enumerate() {
        e.w[near + i] = a64::b((e.w.len() - near - i) as i32);
        e.bail_out(at, n);
    }
    spare.bails = bails;
    for (i, m) in mends.drain(..).enumerate() {
        e.w[near_mends + i] = a64::b((e.w.len() - near_mends - i) as i32);
        e.mend(&m);
    }
    spare.mends = mends;
    // And what the ways out to constant addresses go to until they are joined.
    let mut outs = std::mem::take(&mut e.outs);
    for (branch, rip, on) in outs.drain(..) {
        let jump = takens.iter().find(|&&(_, b)| b == branch).map(|&(j, _)| branch - j);
        e.hand_over(branch, rip, jump, on);
    }
    spare.outs = outs;
    spare.takens = takens;
    let mut e_pads = std::mem::take(&mut e.pads);
    let mut e_lookups = std::mem::take(&mut e.lookups);
    let mut words = e.w;
    // A block that uses the XMM registers loads them after its look, so that the
    // second way in loads them too. (What jumps within the block jumps by a
    // distance, which is the same; the look's own jump is over the loading.) One
    // that jumps to its own start keeps the look it was written with after the
    // loading, for that jump (a loop of one block has loaded them), and has
    // another before, which goes where that one goes.
    if sse {
        let mut first = load_xmm(rip, ordered);
        let over = (first.len() + own_loop as usize) as u32;
        let far = (words[0] >> 5 & 0x3fff) + over;
        debug_assert!(far < 1 << 13);
        let look = words[0] & !(0x3fff << 5) | far << 5;
        if own_loop {
            first.insert(0, look);
            words.splice(0..0, first);
        } else {
            words[0] = look;
            words.splice(1..1, first);
        }
        for start in &mut starts {
            start.0 += over;
        }
        for pad in &mut e_pads {
            pad.0 += over;
        }
        for at in &mut e_lookups {
            *at += over;
        }
        body += over;
        away += over;
    }
    let counted = entry.map(|entry| (entry, e.exits.take().unwrap_or_default(), less));
    Some(Built { words, starts, end: at, seen: e.seen, read: e.read, pads: e_pads, lookups: e_lookups, counted, body, far: away, runs: e.runs })
}

impl Emit<'_> {
    /// The register that holds a source operand in its low bits: the guest's own (or
    /// for AH and its like the byte brought down into `T0`), or memory read into `T0`.
    fn operand(&mut self, ins: &Ins, rm: Rm) -> u8 {
        match rm {
            Rm::Reg(s) => self.small(ins, s, T0),
            Rm::Mem { base, index, disp } => {
                let a = self.place(base, index, disp, size(ins.size) as u32);
                self.mem_at(size(ins.size), Op::Load, T0, a);
                T0
            }
        }
    }

    /// RSP as the number it is, into `to`: its register holds the host's address
    /// while generated code runs (R214).
    fn stack_value(&mut self, to: u8) {
        self.put(a64::arith(true, true, false, to, RSP, BASE, 0));
    }

    /// `held` for an access at RSP and `disp`, by RSP's own register: nothing where
    /// RSP is known to be within the guest's memory and has moved, with `disp`, no
    /// further than `NEAR` since (R146, R148, R208); else RSP is checked here, and
    /// the instruction is the interpreter's if it is outside.
    fn stack_held(&mut self, disp: i64) {
        debug_assert!(disp.unsigned_abs() <= NEAR && !self.plain);
        if !self.strict {
            return;
        }
        if let Some(word) = self.checked[RSP as usize].filter(|&word| word <= self.ins_start)
            && self.moved_since(word, RSP).is_some_and(|moved| (disp + moved).unsigned_abs() <= NEAR)
        {
            return;
        }
        let bits = self.m.size().trailing_zeros();
        self.stack_value(T5);
        self.put(a64::ubfx(T5, T5, bits, 64 - bits));
        self.checks.push((self.w.len(), self.now.1));
        self.put(a64::cbz(true, true, T5, 0));
        self.checked[RSP as usize] = Some(self.w.len());
    }

    /// Where an operand in memory is: at RSP and a constant that the host's own load
    /// or store of `1 << scale` bytes reaches from RSP's register (R214), or at an
    /// address in the guest, made here.
    fn place(&mut self, base: Option<u8>, index: Option<(u8, u32)>, disp: i64, scale: u32) -> At {
        let reached = a64::reaches_scaled(scale, disp) || (-256..256).contains(&disp);
        if base == Some(RSP) && index.is_none() && self.seg == 0 && !self.plain && reached && (!self.ordered || disp < 4096) {
            return At::Slot(disp);
        }
        At::Guest(self.address(base, index, disp))
    }

    /// The same for a vector register's load or store (not ordered: that goes by
    /// general registers and an address).
    fn fplace(&mut self, base: Option<u8>, index: Option<(u8, u32)>, disp: i64, size: FpSize) -> At {
        if self.ordered {
            return At::Guest(self.address(base, index, disp));
        }
        self.place(base, index, disp, fp_scale(size))
    }

    /// `mem` at a place.
    fn mem_at(&mut self, size: Size, op: Op, rt: u8, at: At) {
        let disp = match at {
            At::Guest(a) => return self.mem(size, op, rt, a),
            At::Slot(disp) => disp,
        };
        self.stack_held(disp);
        if !self.ordered || self.refused {
            let access = if a64::reaches_scaled(size as u32, disp) {
                a64::mem_imm(size, op, rt, RSP, disp as u32)
            } else {
                a64::mem_unscaled(size, op, rt, RSP, disp as i32)
            };
            return if self.ordered { self.between(matches!(op, Op::Store), access) } else { self.put(access) };
        }
        self.put(a64::arith_imm(true, disp < 0, false, HOST, RSP, disp.unsigned_abs() as u32, false));
        match op {
            Op::Store => self.put(a64::stlr(size, rt, HOST)),
            Op::Load => self.put(a64::ldapr(size, rt, HOST)),
            Op::LoadSigned => {
                self.put(a64::ldapr(size, rt, HOST));
                self.put(a64::sxt(true, rt, rt, 8 << size as u32));
            }
        }
    }

    /// `fmem` at a place.
    fn fmem_at(&mut self, size: FpSize, load: bool, rt: u8, at: At) {
        match at {
            At::Guest(a) => self.fmem(size, load, rt, a),
            At::Slot(disp) => {
                self.stack_held(disp);
                let scaled = a64::reaches_scaled(fp_scale(size), disp);
                self.put(a64::fp_mem_imm(size, load, rt, RSP, disp as i32, scaled));
            }
        }
    }

    /// `at_a_multiple` of a place. (The base is a multiple of a page.)
    fn at_a_multiple_at(&mut self, at: At) {
        let disp = match at {
            At::Guest(a) => return self.at_a_multiple(a),
            At::Slot(disp) => disp,
        };
        if !self.strict {
            return;
        }
        let (at, n) = self.now;
        let from = if disp & 15 == 0 {
            RSP
        } else {
            self.put(a64::arith_imm(true, false, false, T5, RSP, (disp & 15) as u32, false));
            T5
        };
        self.put(a64::ubfx(T5, from, 0, 4));
        self.bails.push((self.w.len(), at, n));
        self.put(a64::cbz(true, true, T5, 0));
    }

    /// PUSH of a register's 64 bits: one store that moves RSP's register if it is
    /// made, so that a fault finds RSP as it was.
    fn push(&mut self, src: u8) {
        self.stack_held(-8);
        if self.ordered && self.refused {
            self.between(true, a64::mem_pre(Size::X, Op::Store, src, RSP, -8));
        } else if self.ordered {
            self.put(a64::arith_imm(true, true, false, HOST, RSP, 8, false));
            self.put(a64::stlr(Size::X, src, HOST));
            self.put(a64::mov(true, RSP, HOST));
        } else {
            self.put(a64::mem_pre(Size::X, Op::Store, src, RSP, -8));
        }
    }

    /// Two PUSHes in a row, of `first` and then `second`: one store of the pair
    /// (R215). Not ordered.
    fn push_two(&mut self, first: u8, second: u8) {
        self.stack_held(-16);
        self.put(a64::stp_x_pre(second, first, RSP));
    }

    /// Two POPs in a row, into `first` and then `second` (not the same, and neither
    /// RSP): one load of the pair. Not ordered.
    fn pop_two(&mut self, first: u8, second: u8) {
        self.stack_held(0);
        self.put(a64::ldp_x_post(first, second, RSP));
    }

    /// The instruction after this one, at `next`, if it is a PUSH or a POP of a
    /// register that is not RSP (`pop` says which), or the RET after a POP: what
    /// this one can be paired with. Its register, or `T0` for the RET.
    fn pairs_with(&self, next: u64, pop: bool) -> Option<u8> {
        if self.ordered {
            return None;
        }
        let (code, have) = self.m.code_at(next);
        let ins = read(unsafe { std::slice::from_raw_parts(code, have) }, next)?;
        match ins.op {
            0x50..=0x57 if !pop && ins.reg != RSP => Some(ins.reg),
            0x58..=0x5f if pop && ins.reg != RSP => Some(ins.reg),
            0xc3 if pop => Some(T0),
            _ => None,
        }
    }

    /// POP into `to` (not RSP): one load, after which RSP's register is moved.
    fn pop(&mut self, to: u8) {
        self.stack_held(0);
        if self.ordered && self.refused {
            self.between(false, a64::mem_post(Size::X, Op::Load, to, RSP, 8));
        } else if self.ordered {
            self.put(a64::ldapr(Size::X, T0, RSP));
            self.put(a64::arith_imm(true, false, false, RSP, RSP, 8, false));
            self.put(a64::mov(true, to, T0));
        } else {
            self.put(a64::mem_post(Size::X, Op::Load, to, RSP, 8));
        }
    }

    /// ADD or SUB of RSP and a constant (R214). Where neither the record nor the
    /// host's flags are wanted after it, the constant to RSP's register; else the
    /// flags and the record are of RSP as the number it is.
    fn move_stack(&mut self, sub: bool, imm: i64, next: u64) {
        if self.skip && !self.host {
            let (down, by) = if imm < 0 { (!sub, imm.unsigned_abs()) } else { (sub, imm as u64) };
            if by < 4096 {
                self.put(a64::arith_imm(true, down, false, RSP, RSP, by as u32, false));
            } else if by & 0xfff == 0 && by >> 12 < 4096 {
                self.put(a64::arith_imm(true, down, false, RSP, RSP, (by >> 12) as u32, true));
            } else {
                self.constant(T3, by);
                self.put(a64::arith(true, down, false, RSP, RSP, T3, 0));
            }
        } else if !self.skip && !self.exact && self.returns(next) {
            // The record alone (R216): what may read the flags is past a return,
            // and reads the record. The host's flags are said to say nothing, so
            // whatever asks them in this block after all is the interpreter's.
            self.stack_value(REC_A);
            self.constant(REC_B, imm as u64);
            self.put(a64::movz(true, REC_KIND, ((if sub { REC_SUB } else { REC_ADD }) << 8 | 64) as u16, 0));
            let (down, by) = if imm < 0 { (!sub, imm.unsigned_abs()) } else { (sub, imm as u64) };
            if by < 4096 {
                self.put(a64::arith_imm(true, down, false, RSP, RSP, by as u32, false));
            } else {
                self.put(a64::arith(true, sub, false, RSP, RSP, REC_B, 0));
            }
            self.flags = None;
            return;
        } else {
            self.stack_value(T2);
            self.constant(T3, imm as u64);
            self.record(if sub { REC_SUB } else { REC_ADD }, 64, T2, Some(T3));
            self.put(a64::arith(true, sub, true, a64::ZR, T2, T3, 0));
            self.put(a64::arith(true, sub, false, RSP, RSP, T3, 0));
        }
        self.flags = Some(if sub { HostFlags::Sub } else { HostFlags::Add });
    }

    /// Is what stands at `next` POPs into registers and then a RET, or a RET alone:
    /// nothing that asks the host's flags before the block's end. Only whether the
    /// host's flags are worth making rests on the answer (R216).
    fn returns(&self, mut next: u64) -> bool {
        for _ in 0..8 {
            let (code, have) = self.m.code_at(next);
            let Some(ins) = read(unsafe { std::slice::from_raw_parts(code, have) }, next) else {
                return false;
            };
            match ins.op {
                0xc3 => return true,
                0x58..=0x5f => next = next.wrapping_add(ins.len as u64),
                _ => return false,
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    /// R146: the registers a host instruction may write, as the checks of
    /// addresses are taken back by them. Never fewer than it writes.
    #[test]
    fn what_a_host_instruction_may_write() {
        use super::a64::{self, Mem as Op, Size};
        use super::may_write;
        // A load writes its register, not the base or the index of its address.
        assert_eq!(may_write(a64::mem_reg(Size::X, Op::Load, 0, 20, 4)), 1 << 0);
        assert_eq!(may_write(a64::mem_imm(Size::X, Op::Load, 3, 19, 8)), 1 << 3);
        // A store is said to write its register (more than it does).
        assert_eq!(may_write(a64::mem_reg(Size::W, Op::Store, 5, 20, 6)), 1 << 5);
        // Data processing: its Rd.
        assert_eq!(may_write(a64::arith(true, false, false, 7, 7, 1, 0)), 1 << 7);
        assert_eq!(may_write(a64::ubfx(30, 4, 47, 17)), 1 << 30);
        // A pair loads two; written back (after: ldp x2, x3, [x4], #16), three.
        assert_eq!(may_write(0xa940_0c82), 1 << 2 | 1 << 3);
        assert_eq!(may_write(0xa8c1_0c82), 1 << 2 | 1 << 3 | 1 << 4);
        // Written back, a single register (str x0, [x1], #8 and ldr x0, [x1, #8]!).
        assert_eq!(may_write(0xf800_8420) & 1 << 1, 1 << 1);
        assert_eq!(may_write(0xf840_8c20) & (1 << 0 | 1 << 1), 1 << 0 | 1 << 1);
        // Compare-and-swap and swap write the register that gets the old value.
        assert_ne!(may_write(a64::casal(true, 2, 3, 17)) & 1 << 2, 0);
        assert_ne!(may_write(a64::swpal(true, 3, 25, 17)) & 1 << 25, 0);
        // An ordered load writes its register.
        assert_ne!(may_write(a64::ldapr(Size::X, 6, 24)) & 1 << 6, 0);
    }

    /// R148: a register moved by a constant, and what is not that.
    #[test]
    fn a_register_moved_by_a_constant() {
        use super::a64;
        use super::moved_by;
        assert_eq!(moved_by(a64::arith_imm(true, true, false, 4, 4, 8, false), 4), Some(-8));
        assert_eq!(moved_by(a64::arith_imm(true, false, false, 4, 4, 8, false), 4), Some(8));
        assert_eq!(moved_by(a64::arith_imm(true, false, false, 4, 4, 1, true), 4), Some(4096));
        // Into another register, from another, of 32 bits, setting the flags: not.
        assert_eq!(moved_by(a64::arith_imm(true, true, false, 17, 4, 8, false), 4), None);
        assert_eq!(moved_by(a64::arith_imm(true, true, false, 4, 17, 8, false), 4), None);
        assert_eq!(moved_by(a64::arith_imm(false, true, false, 4, 4, 8, false), 4), None);
        assert_eq!(moved_by(a64::arith_imm(true, true, true, 4, 4, 8, false), 4), None);
        assert_eq!(moved_by(a64::mov(true, 4, 17), 4), None);
    }

    /// R146: a jump within an instruction's code, and one that is not.
    #[test]
    fn jumps_within_an_instruction() {
        use super::a64;
        use super::jumps_within;
        // A CBZ two words on, within [10, 20].
        assert!(jumps_within(a64::cbz(true, false, 3, 2), 12, 10, 20));
        // Not written yet: out of the block.
        assert!(!jumps_within(a64::cbz(true, true, 30, 0), 12, 10, 20));
        // Past the end, and back before the start.
        assert!(!jumps_within(a64::b(9), 12, 10, 20));
        assert!(jumps_within(a64::b(8), 12, 10, 20));
        assert!(!jumps_within(a64::b(-3), 12, 10, 20));
        assert!(jumps_within(a64::b(-2), 12, 10, 20));
        // A B.cond, and something that is no jump.
        assert!(jumps_within(a64::b_cond(a64::Cond::Ne, 3), 12, 10, 20));
        assert!(!jumps_within(a64::nop(), 12, 10, 20));
    }

    use super::*;

    fn mem_op(base: Option<u8>, index: Option<(u8, u32)>, disp: i64) -> Rm {
        Rm::Mem { base, index, disp }
    }

    #[test]
    fn instructions_are_read_as_what_they_are() {
        let at = 0x40_1000;
        let ins = |bytes: &[u8]| read(bytes, at).unwrap_or_else(|| panic!("not read: {bytes:02x?}"));
        // add eax, ebx; add rax, r11; mov r9d, [rsi]
        let i = ins(&[0x01, 0xd8]);
        assert_eq!((i.op, i.len, i.size, i.reg, i.rm), (0x01, 2, 32, 3, Rm::Reg(0)));
        let i = ins(&[0x4c, 0x01, 0xd8]);
        assert_eq!((i.len, i.size, i.reg, i.rm), (3, 64, 11, Rm::Reg(0)));
        let i = ins(&[0x44, 0x8b, 0x0e]);
        assert_eq!((i.reg, i.rm), (9, mem_op(Some(6), None, 0)));
        // mov rax, [rbx + rcx*8 + 0x10]; mov eax, [r12]; mov eax, [r13 + 0]
        let i = ins(&[0x48, 0x8b, 0x44, 0xcb, 0x10]);
        assert_eq!((i.len, i.rm), (5, mem_op(Some(3), Some((1, 3)), 0x10)));
        assert_eq!(ins(&[0x41, 0x8b, 0x04, 0x24]).rm, mem_op(Some(12), None, 0));
        assert_eq!(ins(&[0x41, 0x8b, 0x45, 0x00]).rm, mem_op(Some(13), None, 0));
        // mov eax, [r9*4 - 0x80000000]: an index and no base; mov eax, [0x1234]
        assert_eq!(ins(&[0x42, 0x8b, 0x04, 0x8d, 0, 0, 0, 0x80]).rm, mem_op(None, Some((9, 2)), -0x8000_0000));
        assert_eq!(ins(&[0x8b, 0x04, 0x25, 0x34, 0x12, 0, 0]).rm, mem_op(None, None, 0x1234));
        // mov eax, [rip - 8]: from the instruction's end; and with a constant after it
        assert_eq!(ins(&[0x8b, 0x05, 0xf8, 0xff, 0xff, 0xff]).rm, mem_op(None, None, at as i64 + 6 - 8));
        let i = ins(&[0x81, 0x05, 0x10, 0, 0, 0, 0x78, 0x56, 0x34, 0x12]);
        assert_eq!((i.len, i.rm, i.imm), (10, mem_op(None, None, at as i64 + 10 + 0x10), 0x1234_5678));
        // The constants: with their sign from 8 and from 32 bits, whole at 64.
        assert_eq!(ins(&[0x83, 0xe8, 0xff]).imm, -1);
        assert_eq!(ins(&[0x48, 0x81, 0xc4, 0, 0, 0, 0x80]).imm, -0x8000_0000);
        assert_eq!(ins(&[0xb8, 0xff, 0xff, 0xff, 0xff]).imm, -1);
        let i = ins(&[0x49, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!((i.len, i.reg, i.imm), (10, 8, 0x0807_0605_0403_0201));
        // The jumps: where they go.
        assert_eq!(ins(&[0xeb, 0xfe]).imm, at as i64);
        assert_eq!(ins(&[0x74, 0x10]).imm, at as i64 + 0x12);
        assert_eq!(ins(&[0x0f, 0x85, 0, 0x01, 0, 0]).imm, at as i64 + 6 + 0x100);
        assert_eq!(ins(&[0xe8, 0xfb, 0xff, 0xff, 0xff]).imm, at as i64);
        // CALL and JMP through a register and through memory.
        let i = ins(&[0xff, 0xd0]);
        assert_eq!((i.op, i.reg & 7, i.rm), (0xff, 2, Rm::Reg(0)));
        let i = ins(&[0x41, 0xff, 0x24, 0xc3]);
        assert_eq!((i.reg & 7, i.rm), (4, mem_op(Some(11), Some((0, 3)), 0)));
        // Operands of 8 and 16 bits: a byte's opcode is read as its neighbour's.
        let i = ins(&[0x00, 0xd8]);
        assert_eq!((i.op, i.size, i.len), (0x01, 8, 2));
        let i = ins(&[0x66, 0x01, 0xd8]);
        assert_eq!((i.op, i.size, i.len), (0x01, 16, 3));
        let i = ins(&[0x66, 0x81, 0xe1, 0xff, 0x03]);
        assert_eq!((i.op, i.size, i.len, i.imm), (0x81, 16, 5, 0x3ff));
        let i = ins(&[0x80, 0xcc, 0x81]);
        assert_eq!((i.op, i.size, i.reg & 7, i.rm, i.imm), (0x81, 8, 1, Rm::Reg(4), -0x7f));
        let i = ins(&[0xc6, 0x05, 0x10, 0, 0, 0, 0x0a]);
        assert_eq!((i.op, i.size, i.len, i.rm, i.imm), (0xc7, 8, 7, mem_op(None, None, at as i64 + 7 + 0x10), 10));
        let i = ins(&[0x66, 0xc7, 0x06, 0x34, 0x12]);
        assert_eq!((i.op, i.size, i.len, i.imm), (0xc7, 16, 5, 0x1234));
        assert_eq!(ins(&[0x66, 0x83, 0xc0, 0xff]).imm, -1);
        // Shifts of 8 and 16 bits by a constant and by one.
        let i = ins(&[0xc0, 0xea, 0x03]);
        assert_eq!((i.op, i.size, i.reg & 7, i.rm, i.imm), (0xc1, 8, 5, Rm::Reg(2), 3));
        assert_eq!((ins(&[0xd0, 0xe4]).op, ins(&[0xd0, 0xe4]).size), (0xd1, 8));
        assert_eq!(ins(&[0x66, 0x41, 0xc1, 0xf9, 0x07]).size, 16);
        // F7h: TEST has a constant as wide as the operand; NOT has none.
        let i = ins(&[0xf6, 0xc2, 0x80]);
        assert_eq!((i.op, i.size, i.len, i.imm), (0xf7, 8, 3, -0x80));
        assert_eq!(ins(&[0x48, 0xf7, 0xc2, 1, 0, 0, 0]).len, 7);
        assert_eq!(ins(&[0x48, 0xf7, 0xd0]).len, 3);
        // The shifts; the prefixes that are read.
        let i = ins(&[0x48, 0xc1, 0xe0, 0x11]);
        assert_eq!((i.op, i.size, i.reg & 7, i.imm), (0xc1, 64, 4, 0x11));
        assert_eq!(ins(&[0x49, 0xd3, 0xcb]).rm, Rm::Reg(11));
        let i = ins(&[0xf3, 0x4c, 0x0f, 0xbc, 0xc8]);
        assert_eq!((i.op, i.size, i.len, i.reg, i.rm), (0x1bc, 64, 5, 9, Rm::Reg(0)));
        assert_eq!(ins(&[0xf3, 0xc3]).op, 0xc3);
        assert_eq!(ins(&[0xf3, 0x0f, 0x1e, 0xfa]).len, 4);
        let i = ins(&[0x66, 0x2e, 0x0f, 0x1f, 0x84, 0x00, 0, 0, 0, 0]);
        assert_eq!((i.op, i.len), (0x11f, 10));
        assert_eq!((ins(&[0x48, 0x98]).size, ins(&[0x99]).size), (64, 32));
        // The registers in an opcode's low bits.
        assert_eq!(ins(&[0x41, 0x57]).reg, 15);
        assert_eq!(ins(&[0x5d]).reg, 5);
    }

    /// R323: LOCK before the arithmetic of memory; MOVS and STOS with no count;
    /// MOV of a byte register and a constant, read as C6h of the register.
    #[test]
    fn the_locked_arithmetic_the_moves_without_a_count_and_the_byte_constants_are_read() {
        let ins = |bytes: &[u8]| read(bytes, 0x40_1000).unwrap_or_else(|| panic!("{bytes:02x?} is read"));
        for op in [0x01u8, 0x09, 0x21, 0x29, 0x31] {
            let i = ins(&[0xf0, op, 0x1e]);
            assert_eq!((i.op, i.size, i.len, i.lock, i.reg), (op as u16, 32, 3, true, 3));
            assert!(ins(&[0xf0, 0x48, op, 0x1e]).lock && !ins(&[op, 0x1e]).lock);
        }
        for field in [0u8, 1, 4, 5, 6] {
            let i = ins(&[0xf0, 0x83, field << 3 | 6, 0x85]);
            assert_eq!((i.op, i.size, i.len, i.lock, i.reg, i.imm), (0x83, 32, 4, true, field, -0x7b));
            assert_eq!(ins(&[0xf0, 0x48, 0x81, field << 3 | 6, 1, 2, 3, 4]).len, 8);
        }
        for (bytes, op, size, rep) in [(&[0xa4u8][..], 0xa5, 8, false), (&[0xa5], 0xa5, 32, false), (&[0x48, 0xa5], 0xa5, 64, false), (&[0xaa], 0xab, 8, false), (&[0x48, 0xab], 0xab, 64, false), (&[0xf3, 0xa4], 0xa5, 8, true)] {
            let i = ins(bytes);
            assert_eq!((i.op, i.size, i.len, i.rep), (op, size, bytes.len(), rep), "{bytes:02x?}");
        }
        for (bytes, reg, rex) in [(&[0xb0u8, 0x7f][..], 0, false), (&[0xb4, 0x7f], 4, false), (&[0x40, 0xb4, 0x7f], 4, true), (&[0x41, 0xb0, 0x7f], 8, true), (&[0x41, 0xb7, 0x7f], 15, true)] {
            let i = ins(bytes);
            assert_eq!((i.op, i.size, i.len, i.rm, i.reg, i.imm, i.rex), (0xc7, 8, bytes.len(), Rm::Reg(reg), 0, 0x7f, rex), "{bytes:02x?}");
        }
        assert_eq!(ins(&[0xb1, 0x80]).imm, -0x80);
    }

    #[test]
    fn what_is_not_translated_is_not_read() {
        let no = |bytes: &[u8]| assert_eq!(read(bytes, 0x40_1000), None, "{bytes:02x?}");
        no(&[0xf3, 0x90]); // PAUSE: F3h where it is not read
        no(&[0xf2, 0x0f, 0xbc, 0xc3]); // F2h
        no(&[0x67, 0x8b, 0x00]); // a 32-bit address
        no(&[0xf0, 0x11, 0x06]); // LOCK where it is not read: ADC
        no(&[0xf0, 0x39, 0x06]); // CMP
        no(&[0xf0, 0x83, 0x16, 0x05]); // ADC of a constant
        no(&[0xf0, 0x83, 0x3e, 0x05]); // CMP of one
        no(&[0xf0, 0x01, 0xc6]); // of a register
        no(&[0xf0, 0x00, 0x06]); // of 8 bits
        no(&[0x66, 0xf0, 0x01, 0x06]); // of 16
        no(&[0xf0, 0x01, 0x26]); // by RSP
        no(&[0xf0, 0x03, 0x06]); // into a register
        no(&[0xf0, 0xff, 0x06]); // INC
        no(&[0x67, 0xa4]); // MOVSB by addresses of 32 bits
        no(&[0x64, 0xa4]); // from a segment
        no(&[0xf2, 0xa4]); // with F2h
        no(&[0x66, 0x50]); // a 16-bit push
        no(&[0x66, 0xd3, 0xe0]); // a 16-bit shift by CL
        no(&[0xc0, 0xc0, 0x03]); // an 8-bit rotation
        no(&[0xd2, 0xe0]); // an 8-bit shift by CL
        no(&[0xc0, 0x26, 0x03]); // an 8-bit shift of memory
        no(&[0x66, 0x11, 0xd8]); // a 16-bit ADC
        no(&[0x10, 0xd8]); // an 8-bit one
        no(&[0x66, 0xf7, 0xe3]); // a 16-bit MUL
        no(&[0xf6, 0xf3]); // an 8-bit DIV
        no(&[0x66, 0x0f, 0xc8]); // a 16-bit BSWAP
        no(&[0xc1, 0x0e, 0x03]); // a rotation of memory (a shift of it by a constant is read: R274)
        no(&[0xc1, 0x26, 0x20]); // a shift of memory by nothing
        no(&[0x66, 0xc1, 0x26, 0x03]); // a shift of 16 bits of memory
        no(&[0xd1, 0xd0]); // RCL
        no(&[0xf7, 0x1e]); // NEG of memory
        no(&[0xf6, 0xdb]); // NEG of a byte
        no(&[0x66, 0x0f, 0xbc, 0xc3]); // a 16-bit BSF
        no(&[0x66, 0x98]); // CBW
        no(&[0x66, 0x0f, 0xa3, 0xd8]); // a 16-bit BT
        no(&[0x0f, 0xa3, 0x18]); // BT of memory
        no(&[0x8d, 0xc0]); // LEA of a register
        no(&[0xc7, 0xf8, 0, 0, 0, 0]); // C7h's other field
        no(&[0x66, 0x41, 0x90]); // XCHG R8W, AX: of 16 bits
        no(&[0x0f, 0x05]); // SYSCALL
        no(&[0x66, 0xff, 0xc0]); // INC of 16 bits
        no(&[0x67, 0xff, 0x00]); // INC through a 32-bit address
        // Cut short anywhere, it is not read.
        let whole = [0x48u8, 0x81, 0x84, 0xcb, 0x10, 0x20, 0x30, 0x40, 1, 2, 3, 4];
        assert!(read(&whole, 0).is_some());
        for n in 0..whole.len() {
            no(&whole[..n]);
        }
        // With REX, register 4 as a byte is SPL: read.
        assert!(read(&[0x40, 0x0f, 0xb6, 0xc4], 0).is_some());
    }

    /// R310: what was read before is given again only for the same bytes at the
    /// same address, read as the same CPU.
    #[test]
    fn an_instruction_read_before_is_read_again_when_its_bytes_are_others() {
        use super::{Ins, Read, read};
        use crate::mem::{Mem, R, W, X};
        const CODE: u64 = 0x40_0000;
        let mut m = Mem::reserve().unwrap();
        m.map(CODE, 8192, R | W | X).unwrap();
        let mut memo = Read::default();
        let mut reads = |m: &mut Mem, at: u64, bytes: &[u8]| -> Option<Ins> {
            m.write_bytes(at, bytes).unwrap();
            let (code, have) = m.code_at(at);
            let plain = read(unsafe { std::slice::from_raw_parts(code, have) }, at);
            assert_eq!(memo.once(m, at), plain, "{bytes:02x?} at {at:#x}");
            assert_eq!(memo.once(m, at), plain, "{bytes:02x?} at {at:#x}, a second time");
            plain
        };
        // mov eax, ebx; then add eax, ebx where it was.
        let mov = reads(&mut m, CODE, &[0x89, 0xd8]).unwrap();
        let add = reads(&mut m, CODE, &[0x01, 0xd8]).unwrap();
        assert_eq!((mov.op, add.op), (0x89, 0x01));
        // The same bytes at an address that falls in the same slot: relative to
        // RIP, another address.
        let near = reads(&mut m, CODE, &[0x8b, 0x05, 0x10, 0, 0, 0]).unwrap();
        let far = reads(&mut m, CODE + super::READ_SLOTS as u64, &[0x8b, 0x05, 0x10, 0, 0, 0]).unwrap();
        assert_ne!(near.rm, far.rm);
        assert_eq!(reads(&mut m, CODE, &[0x8b, 0x05, 0x10, 0, 0, 0]), Some(near));
        // Fifteen bytes that differ in the last alone: add dword [rsp + d], i
        // behind four prefixes that do nothing.
        let mut long = [0x2e, 0x2e, 0x2e, 0x2e, 0x81, 0x84, 0x24, 0x10, 0x20, 0, 0, 1, 2, 3, 4];
        let one = reads(&mut m, CODE, &long).unwrap();
        long[14] = 5;
        let other = reads(&mut m, CODE, &long).unwrap();
        assert_eq!(one.len, 15);
        assert_ne!(one.imm, other.imm);
        // In the eighth byte alone.
        long[7] = 0x11;
        assert_ne!(reads(&mut m, CODE, &long).unwrap().rm, other.rm);
        // At a page's end with nothing after it: the bytes there are, and one
        // fewer of them is another instruction or none.
        let end = CODE + 8192;
        assert_eq!(reads(&mut m, end - 2, &[0x89, 0xd8]).map(|i| i.op), Some(0x89));
        assert_eq!(reads(&mut m, end - 1, &[0x89]), None);
        assert_eq!(reads(&mut m, end - 1, &[0x90]).map(|i| i.len), Some(1));
        // One byte at a page's end, and then the page after it is there, of
        // zeros: the same bytes with nothing after them were none.
        assert_eq!(reads(&mut m, end - 1, &[0x89]), None);
        m.map(end, 4096, R | W | X).unwrap();
        assert_eq!(reads(&mut m, end - 1, &[0x89]).map(|i| i.len), Some(2));
        // VFMADD231PD is a Haswell's: none as an Ivy Bridge, one as a Haswell, and
        // none again.
        let fma = [0xc4, 0xe2, 0xf1, 0xb8, 0xc2];
        assert_eq!(reads(&mut m, CODE, &fma), None);
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let as_a_haswell = reads(&mut m, CODE, &fma);
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        assert!(as_a_haswell.is_some());
        assert_eq!(reads(&mut m, CODE, &fma), None);
        // Where nothing is mapped there is nothing to read.
        assert_eq!(memo.once(&m, end + 4096), None);
    }
}
