//! The arm64 instructions the JIT writes, each a function that gives its 32 bits
//! (ADR 0014, point 10). Only the forms used; each is held by a test to what the
//! system's assembler gives for the same instruction.
//!
//! A register is its number, 0 to 30; 31 is the zero register or the stack pointer, as
//! the instruction has it. `sf` chooses the 64-bit form (X registers) over the 32-bit
//! one (W registers), which clears the upper half of what it writes.

pub const ZR: u8 = 31;

/// The conditions, by their numbers in an instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Cond {
    Eq = 0,
    Ne = 1,
    Hs = 2,
    Lo = 3,
    Mi = 4,
    Pl = 5,
    Vs = 6,
    Vc = 7,
    Hi = 8,
    Ls = 9,
    Ge = 10,
    Lt = 11,
    Gt = 12,
    Le = 13,
}

impl Cond {
    /// The condition that holds when this one does not.
    pub fn not(self) -> Cond {
        // A condition and its opposite differ in the lowest bit.
        unsafe { std::mem::transmute(self as u8 ^ 1) }
    }
}

fn r(reg: u8) -> u32 {
    debug_assert!(reg < 32);
    reg as u32
}

fn sf(wide: bool) -> u32 {
    (wide as u32) << 31
}

/// MOVZ, MOVN and MOVK: sixteen bits put at `shift` (0, 16, 32 or 48), the rest of
/// the register zero, ones, or kept.
pub fn movz(wide: bool, rd: u8, imm: u16, shift: u32) -> u32 {
    sf(wide) | 0x5280_0000 | (shift / 16) << 21 | (imm as u32) << 5 | r(rd)
}

pub fn movn(wide: bool, rd: u8, imm: u16, shift: u32) -> u32 {
    sf(wide) | 0x1280_0000 | (shift / 16) << 21 | (imm as u32) << 5 | r(rd)
}

pub fn movk(wide: bool, rd: u8, imm: u16, shift: u32) -> u32 {
    sf(wide) | 0x7280_0000 | (shift / 16) << 21 | (imm as u32) << 5 | r(rd)
}

/// A register to a register.
pub fn mov(wide: bool, rd: u8, rm: u8) -> u32 {
    logic(wide, Logic::Orr, rd, ZR, rm)
}

/// ADD or SUB of two registers, the second shifted left by `lsl`; with `flags`, ADDS
/// or SUBS.
pub fn arith(wide: bool, sub: bool, flags: bool, rd: u8, rn: u8, rm: u8, lsl: u32) -> u32 {
    sf(wide) | (sub as u32) << 30 | (flags as u32) << 29 | 0x0b00_0000 | r(rm) << 16 | lsl << 10 | r(rn) << 5 | r(rd)
}

/// ADD or SUB of a register and a constant of twelve bits, or of twelve bits moved up
/// by twelve (`high`). Register 31 is here the stack pointer, except as the result of
/// one that sets the flags.
pub fn arith_imm(wide: bool, sub: bool, flags: bool, rd: u8, rn: u8, imm: u32, high: bool) -> u32 {
    debug_assert!(imm < 4096);
    sf(wide) | (sub as u32) << 30 | (flags as u32) << 29 | 0x1100_0000 | (high as u32) << 22 | imm << 10 | r(rn) << 5 | r(rd)
}

/// ADCS, or SBCS (`sub`): with the host's carry, and setting its flags.
pub fn with_carry(wide: bool, sub: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    sf(wide) | (sub as u32) << 30 | 0x3a00_0000 | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// A compare of a register with another shifted right by `by`, its sign kept.
pub fn cmp_asr(rn: u8, rm: u8, by: u32) -> u32 {
    arith(true, true, true, ZR, rn, rm, by) | 2 << 22
}

/// OR of a 64-bit register and another moved left by `by`.
pub fn orr_lsl(rd: u8, rn: u8, rm: u8, by: u32) -> u32 {
    logic(true, Logic::Orr, rd, rn, rm) | by << 10
}

/// The upper half of the product of two 64-bit registers.
pub fn mulh(signed: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    (if signed { 0x9b40_7c00 } else { 0x9bc0_7c00 }) | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// The 64-bit product of two 32-bit registers.
pub fn mull(signed: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    (if signed { 0x9b20_7c00 } else { 0x9ba0_7c00 }) | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// A quotient, cut off toward zero; a divisor of zero gives zero.
pub fn div(wide: bool, signed: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    sf(wide) | (if signed { 0x1ac0_0c00 } else { 0x1ac0_0800 }) | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// `ra` less the product of `rn` and `rm`.
pub fn msub(wide: bool, rd: u8, rn: u8, rm: u8, ra: u8) -> u32 {
    sf(wide) | 0x1b00_8000 | r(rm) << 16 | r(ra) << 10 | r(rn) << 5 | r(rd)
}

/// A register's bytes end for end.
pub fn rev(wide: bool, rd: u8, rn: u8) -> u32 {
    (if wide { 0xdac0_0c00 } else { 0x5ac0_0800 }) | r(rn) << 5 | r(rd)
}

#[derive(Clone, Copy)]
pub enum Logic {
    And = 0,
    Orr = 1,
    Eor = 2,
    /// AND that sets the flags: N and Z from the result, C and V cleared.
    Ands = 3,
}

pub fn logic(wide: bool, op: Logic, rd: u8, rn: u8, rm: u8) -> u32 {
    sf(wide) | (op as u32) << 29 | 0x0a00_0000 | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// Every bit of a register turned over (ORN with the zero register).
/// BIC: `rn` and not `rm`.
pub fn bic(wide: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    logic(wide, Logic::And, rd, rn, rm) | 1 << 21
}

/// BICS: BIC that sets the flags as ANDS does.
pub fn bics(wide: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    logic(wide, Logic::Ands, rd, rn, rm) | 1 << 21
}

pub fn mvn(wide: bool, rd: u8, rm: u8) -> u32 {
    logic(wide, Logic::Orr, rd, ZR, rm) | 1 << 21
}

/// How much memory a load or a store is of: its `size` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    B = 0,
    H = 1,
    W = 2,
    X = 3,
}

/// What a load does with the bits above what it read, or that it is a store.
#[derive(Clone, Copy)]
pub enum Mem {
    Store = 0,
    /// The rest of the register zero.
    Load = 1,
    /// The rest of the 64-bit register the sign.
    LoadSigned = 2,
}

/// A load or a store at the sum of two registers.
pub fn mem_reg(size: Size, op: Mem, rt: u8, rn: u8, rm: u8) -> u32 {
    (size as u32) << 30 | 0x3820_6800 | (op as u32) << 22 | r(rm) << 16 | r(rn) << 5 | r(rt)
}

/// A load that sees every store released before it, and a store that releases: at a
/// register's address and nowhere else. Between threads these keep the order x86
/// keeps (ADR 0019, point D). The rest of the register a load writes is zero.
pub fn ldapr(size: Size, rt: u8, rn: u8) -> u32 {
    (size as u32) << 30 | 0x38bf_c000 | r(rn) << 5 | r(rt)
}

pub fn stlr(size: Size, rt: u8, rn: u8) -> u32 {
    (size as u32) << 30 | 0x089f_fc00 | r(rn) << 5 | r(rt)
}

/// A full barrier: every access before it is done before any after it begins.
pub const DMB_ISH: u32 = 0xd503_3bbf;

/// The bytes an ordered load or store (`ldapr`, `stlr`) is of, if `word` is one.
pub fn ordered_size(word: u32) -> Option<u64> {
    matches!(word & 0x3fff_fc00, 0x38bf_c000 | 0x089f_fc00).then(|| 1 << (word >> 30))
}

/// A load or a store at a register and a constant, which is a multiple of the size and
/// less than 4096 of them.
pub fn mem_imm(size: Size, op: Mem, rt: u8, rn: u8, offset: u32) -> u32 {
    let scaled = offset >> size as u32;
    debug_assert!(scaled << size as u32 == offset && scaled < 4096);
    (size as u32) << 30 | 0x3900_0000 | (op as u32) << 22 | scaled << 10 | r(rn) << 5 | r(rt)
}

/// Whether `mem_imm` reaches a register and this constant with this size.
pub fn reaches_scaled(scale: u32, offset: i64) -> bool {
    offset >= 0 && offset & ((1 << scale) - 1) == 0 && offset >> scale < 4096
}

/// A load or a store at a register and a constant from -256 to 255, a multiple of
/// the size or not (LDUR, STUR).
pub fn mem_unscaled(size: Size, op: Mem, rt: u8, rn: u8, offset: i32) -> u32 {
    debug_assert!((-256..256).contains(&offset));
    (size as u32) << 30 | 0x3800_0000 | (op as u32) << 22 | (offset as u32 & 0x1ff) << 12 | r(rn) << 5 | r(rt)
}

/// A store at a register less a constant, the register left there (the address is
/// written back only if the store is made), and a load at a register, the constant
/// added to it after: the constants from -256 to 255.
pub fn mem_pre(size: Size, op: Mem, rt: u8, rn: u8, offset: i32) -> u32 {
    mem_unscaled(size, op, rt, rn, offset) | 0xc00
}

pub fn mem_post(size: Size, op: Mem, rt: u8, rn: u8, offset: i32) -> u32 {
    mem_unscaled(size, op, rt, rn, offset) | 0x400
}

fn bitfield(wide: bool, signed: bool, rd: u8, rn: u8, immr: u32, imms: u32) -> u32 {
    sf(wide) | if signed { 0x1300_0000 } else { 0x5300_0000 } | (wide as u32) << 22 | immr << 16 | imms << 10 | r(rn) << 5 | r(rd)
}

/// Shifts by a constant that is less than the register's width (and for LSL more than
/// nothing is not asked: a shift of zero is a move).
pub fn lsl(wide: bool, rd: u8, rn: u8, by: u32) -> u32 {
    let bits = if wide { 64 } else { 32 };
    bitfield(wide, false, rd, rn, (bits - by) % bits, bits - 1 - by)
}

pub fn lsr(wide: bool, rd: u8, rn: u8, by: u32) -> u32 {
    bitfield(wide, false, rd, rn, by, if wide { 63 } else { 31 })
}

pub fn asr(wide: bool, rd: u8, rn: u8, by: u32) -> u32 {
    bitfield(wide, true, rd, rn, by, if wide { 63 } else { 31 })
}

/// A shift or a rotation to the right by a register's low bits (five of them for a
/// 32-bit register, six for a 64-bit one): LSLV, LSRV, ASRV, RORV.
#[derive(Clone, Copy)]
pub enum Shift {
    Lsl = 0,
    Lsr = 1,
    Asr = 2,
    Ror = 3,
}

pub fn shift_reg(wide: bool, op: Shift, rd: u8, rn: u8, rm: u8) -> u32 {
    sf(wide) | 0x1ac0_2000 | (op as u32) << 10 | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// A rotation to the right by a constant less than the register's width.
/// The lowest 32 or 64 bits of `high` above `low` moved right by `by` (EXTR).
pub fn extr(wide: bool, rd: u8, high: u8, low: u8, by: u32) -> u32 {
    sf(wide) | 0x1380_0000 | (wide as u32) << 22 | r(low) << 16 | by << 10 | r(high) << 5 | r(rd)
}

pub fn ror(wide: bool, rd: u8, rn: u8, by: u32) -> u32 {
    sf(wide) | 0x1380_0000 | (wide as u32) << 22 | r(rn) << 16 | by << 10 | r(rn) << 5 | r(rd)
}

/// How many zero bits a register has above its highest one; and its bits end for end.
pub fn clz(wide: bool, rd: u8, rn: u8) -> u32 {
    sf(wide) | 0x5ac0_1000 | r(rn) << 5 | r(rd)
}

pub fn rbit(wide: bool, rd: u8, rn: u8) -> u32 {
    sf(wide) | 0x5ac0_0000 | r(rn) << 5 | r(rd)
}

/// The low `width` bits of `rn` put into `rd` at bit `lsb`, the rest of `rd` kept.
pub fn bfi(rd: u8, rn: u8, lsb: u32, width: u32) -> u32 {
    0xb340_0000 | (64 - lsb) % 64 << 16 | (width - 1) << 10 | r(rn) << 5 | r(rd)
}

/// `width` bits of a 64-bit register from bit `lsb` up, the rest zero.
pub fn ubfx(rd: u8, rn: u8, lsb: u32, width: u32) -> u32 {
    bitfield(true, false, rd, rn, lsb, lsb + width - 1)
}

/// `width` bits of a register from bit `lsb` up, with their sign.
pub fn sbfx(wide: bool, rd: u8, rn: u8, lsb: u32, width: u32) -> u32 {
    bitfield(wide, true, rd, rn, lsb, lsb + width - 1)
}

/// The low `bits` (8, 16 or 32) of a register with their sign, to all of a register.
pub fn sxt(wide: bool, rd: u8, rn: u8, bits: u32) -> u32 {
    bitfield(wide, true, rd, rn, 0, bits - 1)
}

/// The low `bits` (8 or 16) of a register, the rest zero.
pub fn uxt(rd: u8, rn: u8, bits: u32) -> u32 {
    bitfield(false, false, rd, rn, 0, bits - 1)
}

pub fn mul(wide: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    sf(wide) | 0x1b00_7c00 | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// A jump by `words` instructions from this one, forward or back.
pub fn b(words: i32) -> u32 {
    debug_assert!((-(1 << 25)..1 << 25).contains(&words));
    0x1400_0000 | (words as u32 & 0x03ff_ffff)
}

pub fn b_cond(cond: Cond, words: i32) -> u32 {
    debug_assert!((-(1 << 18)..1 << 18).contains(&words));
    0x5400_0000 | (words as u32 & 0x7_ffff) << 5 | cond as u32
}

/// The same with the condition as its four bits, as read from a `b.cond` (R195).
pub fn b_cond_bits(cond: u32, words: i32) -> u32 {
    debug_assert!(cond < 16 && (-(1 << 18)..1 << 18).contains(&words));
    0x5400_0000 | (words as u32 & 0x7_ffff) << 5 | cond
}

/// A jump if a register is zero, or (`nonzero`) if it is not.
pub fn cbz(wide: bool, nonzero: bool, rt: u8, words: i32) -> u32 {
    debug_assert!((-(1 << 18)..1 << 18).contains(&words));
    sf(wide) | 0x3400_0000 | (nonzero as u32) << 24 | (words as u32 & 0x7_ffff) << 5 | r(rt)
}

/// The address `bytes` from this instruction, into a register.
pub fn adr(rd: u8, bytes: i32) -> u32 {
    debug_assert!((-(1 << 20)..1 << 20).contains(&bytes));
    0x1000_0000 | (bytes as u32 & 3) << 29 | (bytes as u32 >> 2 & 0x7_ffff) << 5 | r(rd)
}

/// A jump by `words` if the top bit of a 64-bit register is set.
pub fn tbnz_top(rt: u8, words: i32) -> u32 {
    debug_assert!((-(1 << 13)..1 << 13).contains(&words));
    0xb7f8_0000 | (words as u32 & 0x3fff) << 5 | r(rt)
}

/// A jump by `words` if bit `bit` of a register is clear.
pub fn tbz(rt: u8, bit: u32, words: i32) -> u32 {
    debug_assert!(bit < 64 && (-(1 << 13)..1 << 13).contains(&words));
    0x3600_0000 | (bit >> 5) << 31 | (bit & 31) << 19 | (words as u32 & 0x3fff) << 5 | r(rt)
}

/// A jump by `words` if bit `bit` of a register is set.
pub fn tbnz(rt: u8, bit: u32, words: i32) -> u32 {
    tbz(rt, bit, words) | 1 << 24
}

/// A call through a register: the address after in x30.
pub fn blr(rn: u8) -> u32 {
    0xd63f_0000 | r(rn) << 5
}

pub fn br(rn: u8) -> u32 {
    0xd61f_0000 | r(rn) << 5
}

/// A call: the jump of `b`, with the address after it left in x30 and, what it is
/// used for here, remembered by the processor as where the next return goes.
pub fn bl(words: i32) -> u32 {
    debug_assert!((-(1 << 25)..1 << 25).contains(&words));
    0x9400_0000 | (words as u32 & 0x03ff_ffff)
}

/// A jump to the address in a register that the processor takes for a return.
pub fn ret_to(rn: u8) -> u32 {
    0xd65f_0000 | r(rn) << 5
}

pub fn ret() -> u32 {
    0xd65f_03c0
}

/// `rn` if the condition holds, else `rm`.
pub fn csel(wide: bool, rd: u8, rn: u8, rm: u8, cond: Cond) -> u32 {
    sf(wide) | 0x1a80_0000 | r(rm) << 16 | (cond as u32) << 12 | r(rn) << 5 | r(rd)
}

/// CASAL: if the memory at `rn` holds what `rs` does, `rt` is stored there; either
/// way `rs` is given what the memory held. One act to every other thread, and with
/// the order of an acquiring load and a releasing store (ARMv8.1's atomics).
pub fn casal(wide: bool, rs: u8, rt: u8, rn: u8) -> u32 {
    (if wide { 0xc8e0_fc00 } else { 0x88e0_fc00 }) | r(rs) << 16 | r(rn) << 5 | r(rt)
}

/// SWPAL: `rs` is stored in the memory at `rn` and `rt` given what was there, as one
/// act, ordered as CASAL is.
pub fn swpal(wide: bool, rs: u8, rt: u8, rn: u8) -> u32 {
    (if wide { 0xf8e0_8000 } else { 0xb8e0_8000 }) | r(rs) << 16 | r(rn) << 5 | r(rt)
}

/// What the host does to memory as one act (`atomic`).
#[derive(Clone, Copy)]
pub enum Atomic {
    Add = 0,
    Clear = 1,
    Eor = 2,
    Set = 3,
}

/// LDADDAL, LDCLRAL, LDEORAL, LDSETAL: the memory at `rn` has `rs` added to it, or
/// the bits of `rs` cleared in it, or is made its exclusive or with `rs`, or has the
/// bits of `rs` set in it, and `rt` is given what was there, as one act, ordered
/// as CASAL is.
pub fn atomic(wide: bool, what: Atomic, rs: u8, rt: u8, rn: u8) -> u32 {
    (if wide { 0xf8e0_0000 } else { 0xb8e0_0000 }) | r(rs) << 16 | (what as u32) << 12 | r(rn) << 5 | r(rt)
}

/// One if the condition holds, else zero.
pub fn cset(wide: bool, rd: u8, cond: Cond) -> u32 {
    sf(wide) | 0x1a9f_07e0 | (cond.not() as u32) << 12 | r(rd)
}

pub fn nop() -> u32 {
    0xd503_201f
}

/// A trap: what is put where nothing should ever run.
pub fn brk() -> u32 {
    0xd420_0000
}

/// The instructions that put any 64-bit number in a register: one to four of them,
/// written into `out`; how many is given back.
pub fn mov_imm(rd: u8, value: u64, out: &mut [u32; 4]) -> usize {
    let parts: [u16; 4] = std::array::from_fn(|i| (value >> (16 * i)) as u16);
    let mut n = 0;
    for (i, part) in parts.into_iter().enumerate() {
        if part != 0 {
            let shift = 16 * i as u32;
            out[n] = if n == 0 { movz(true, rd, part, shift) } else { movk(true, rd, part, shift) };
            n += 1;
        }
    }
    if n == 0 {
        out[0] = movz(true, rd, 0, 0);
        n = 1;
    }
    n
}

// ---- Floating point and the vector registers (ADR 0015) -----------------------------------
//
// A vector register is its number, 0 to 31. `double` chooses the 64-bit element (D
// registers) over the 32-bit one (S registers).

fn ty(double: bool) -> u32 {
    (double as u32) << 22
}

/// The four of arithmetic with two operands, by their numbers in an instruction.
#[derive(Clone, Copy)]
pub enum Fp {
    Mul = 0,
    Div = 1,
    Add = 2,
    Sub = 3,
}

pub fn fp_arith(double: bool, op: Fp, rd: u8, rn: u8, rm: u8) -> u32 {
    0x1e20_0800 | ty(double) | r(rm) << 16 | (op as u32) << 12 | r(rn) << 5 | r(rd)
}

/// FMADD and its three: `ra` and `rn` times `rm`, rounded once. With `minus` the
/// product is taken off (FMSUB); with `negated` both signs are turned first
/// (FNMADD, and with `minus` FNMSUB: the product less `ra`).
pub fn fmadd(double: bool, negated: bool, minus: bool, rd: u8, rn: u8, rm: u8, ra: u8) -> u32 {
    0x1f00_0000 | ty(double) | (negated as u32) << 21 | r(rm) << 16 | (minus as u32) << 15 | r(ra) << 10 | r(rn) << 5 | r(rd)
}

/// A comparison of one number that makes its answer every bit of the element (the
/// rest of `rd` zero): equal, at least, greater. Of what is not a number the answer
/// is no; FCMEQ says an invalid operation of a signalling one alone, the other two
/// of any (as x86's quiet and signalling comparisons do: R249).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fcm {
    Eq = 0x5e20_e400,
    Ge = 0x7e20_e400,
    Gt = 0x7ea0_e400,
}

pub fn fcm(op: Fcm, double: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    op as u32 | ty(double) | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// The same comparisons of every element of a vector register.
pub fn vfcm(op: Fcm, double: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    fcm(op, double, rd, rn, rm) & !0x1000_0000
}

/// The four of arithmetic on every element of a vector register (R255).
pub fn vfp(double: bool, op: Fp, rd: u8, rn: u8, rm: u8) -> u32 {
    let base = match op {
        Fp::Add => 0x4e20_d400,
        Fp::Sub => 0x4ea0_d400,
        Fp::Mul => 0x6e20_dc00,
        Fp::Div => 0x6e20_fc00,
    };
    base | ty(double) | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// FMLA and FMLS on every element (R258): `rd` and `rn` times `rm`, rounded once;
/// with `minus`, `rd` less that product.
pub fn vfmla(double: bool, minus: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    0x4e20_cc00 | (minus as u32) << 23 | ty(double) | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// The sign of every element turned.
pub fn vfneg(double: bool, rd: u8, rn: u8) -> u32 {
    0x6ea0_f800 | ty(double) | r(rn) << 5 | r(rd)
}

/// The square root of every element.
pub fn vfsqrt(double: bool, rd: u8, rn: u8) -> u32 {
    0x6ea1_f800 | ty(double) | r(rn) << 5 | r(rd)
}

/// The two singles of the lower half as two doubles (FCVTL), or two doubles as two
/// singles in the lower half, the upper zero (FCVTN) (R272).
pub fn vfcvt(to_double: bool, rd: u8, rn: u8) -> u32 {
    (if to_double { 0x0e61_7800 } else { 0x0e61_6800 }) | r(rn) << 5 | r(rd)
}

/// The ways a float is made a whole number that is still a float (R272): to the
/// nearest, even of two as near (FRINTN), down, up and toward zero (FRINTM, P,
/// Z), none of which says that the number was not whole; and by the rounding the
/// host is set to, saying so (FRINTX).
#[derive(Clone, Copy)]
pub enum Whole {
    Nearest,
    Down,
    Up,
    Cut,
    Said,
}

/// Of one float, the rest of the register written made zero.
pub fn frint(kind: Whole, double: bool, rd: u8, rn: u8) -> u32 {
    let base = match kind {
        Whole::Nearest => 0x1e24_4000,
        Whole::Down => 0x1e25_4000,
        Whole::Up => 0x1e24_c000,
        Whole::Cut => 0x1e25_c000,
        Whole::Said => 0x1e27_4000,
    };
    base | ty(double) | r(rn) << 5 | r(rd)
}

/// And of every element.
pub fn vfrint(kind: Whole, double: bool, rd: u8, rn: u8) -> u32 {
    let base = match kind {
        Whole::Nearest => 0x4e21_8800,
        Whole::Down => 0x4e21_9800,
        Whole::Up => 0x4ea1_8800,
        Whole::Cut => 0x4ea1_9800,
        Whole::Said => 0x6e21_9800,
    };
    base | ty(double) | r(rn) << 5 | r(rd)
}

/// The sums of each pair of neighbours, `rn`'s in the lower half and `rm`'s in the
/// upper (FADDP) (R272).
pub fn vfaddp(double: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    0x6e20_d400 | ty(double) | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// Each element of `rn` as one of half its width (`lane` is the narrower), what
/// does not fit being the nearest that does: signed to signed (SQXTN), or with
/// `unsigned` signed to unsigned (SQXTUN). Into the lower half of `rd` with the
/// upper made zero, or with `second` into the upper with the lower kept (R272).
pub fn narrow(unsigned: bool, second: bool, lane: Lane, rd: u8, rn: u8) -> u32 {
    (if unsigned { 0x2e21_2800 } else { 0x0e21_4800 }) | (second as u32) << 30 | (lane as u32) << 22 | r(rn) << 5 | r(rd)
}

/// The largest of a vector register's elements, two doubles or four singles, as a
/// scalar: not a number if any of them is not (FMAXP, FMAXV), and nothing said of a
/// quiet one.
pub fn fmax_across(double: bool, rd: u8, rn: u8) -> u32 {
    (if double { 0x7e70_f800 } else { 0x6e30_f800 }) | r(rn) << 5 | r(rd)
}

/// The larger of each two elements, not a number if either is not (FMAX; R297).
pub fn vfmax(double: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    0x4e20_f400 | ty(double) | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// The larger of each two elements (FMAX) or the smaller (FMIN), or of the lowest
/// two alone: not a number if either is not, and an invalid operation of a
/// signalling one alone (R309).
pub fn extreme(larger: bool, packed: bool, double: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    let op = match (packed, larger) {
        (true, true) => 0x4e20_f400,
        (true, false) => 0x4ea0_f400,
        (false, true) => 0x1e20_4800,
        (false, false) => 0x1e20_5800,
    };
    op | ty(double) | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// Four 32-bit integers as singles (SCVTF), rounded as the host is set to; and
/// four singles as integers, cut off toward zero (FCVTZS): what does not fit is the
/// largest or the smallest integer and what is not a number is zero, as of one
/// float (R282).
pub fn vscvtf(rd: u8, rn: u8) -> u32 {
    0x4e21_d800 | r(rn) << 5 | r(rd)
}

pub fn vfcvtzs(rd: u8, rn: u8) -> u32 {
    0x4ea1_b800 | r(rn) << 5 | r(rd)
}

/// Each of four elements of 32 bits 8000_0000h (MOVI), or with `turned`
/// 7FFF_FFFFh (MVNI) (R282).
pub fn movi_top(turned: bool, rd: u8) -> u32 {
    0x4f04_6400 | (turned as u32) << 29 | r(rd)
}

/// Every bit of a vector register turned.
pub fn vnot(rd: u8, rn: u8) -> u32 {
    0x6e20_5800 | r(rn) << 5 | r(rd)
}

/// Each bit of `rd` from `rn` where `rd`'s was set, else from `rm` (BSL).
pub fn bsl(rd: u8, rn: u8, rm: u8) -> u32 {
    0x6e60_1c00 | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// `rn` put into `rd` where `by`'s bits are set (BIT), the rest of `rd` left.
pub fn bit(rd: u8, rn: u8, by: u8) -> u32 {
    0x6ea0_1c00 | r(by) << 16 | r(rn) << 5 | r(rd)
}

/// `rn` put into `rd` where `by`'s bits are clear (BIF), the rest of `rd` left.
pub fn bif(rd: u8, rn: u8, by: u8) -> u32 {
    0x6ee0_1c00 | r(by) << 16 | r(rn) << 5 | r(rd)
}

/// The host's flags (N, Z, C, V) written from bits 31 to 28 of a general register.
pub fn msr_nzcv(rt: u8) -> u32 {
    0xd51b_4200 | r(rt)
}

/// The host's flags of floats to a general register.
pub fn mrs_fpsr(rt: u8) -> u32 {
    0xd53b_4420 | r(rt)
}

pub fn fsqrt(double: bool, rd: u8, rn: u8) -> u32 {
    0x1e21_c000 | ty(double) | r(rn) << 5 | r(rd)
}

/// A comparison that sets the host's flags: less 1000, equal 0110, greater 0010, and
/// 0011 where either is not a number (R019).
pub fn fcmp(double: bool, rn: u8, rm: u8) -> u32 {
    0x1e20_2000 | ty(double) | r(rm) << 16 | r(rn) << 5
}

/// The same, which says an invalid operation of any operand that is not a number,
/// where FCMP says it of a signalling one alone (FCMPE).
pub fn fcmpe(double: bool, rn: u8, rm: u8) -> u32 {
    fcmp(double, rn, rm) | 0x10
}

/// The same comparison if the condition holds; else the flags are `nzcv`.
pub fn fccmp(double: bool, rn: u8, rm: u8, nzcv: u32, cond: Cond) -> u32 {
    0x1e20_0400 | ty(double) | r(rm) << 16 | (cond as u32) << 12 | r(rn) << 5 | nzcv
}

/// `rn` if the condition holds, else `rm`.
pub fn fcsel(double: bool, rd: u8, rn: u8, rm: u8, cond: Cond) -> u32 {
    0x1e20_0c00 | ty(double) | r(rm) << 16 | (cond as u32) << 12 | r(rn) << 5 | r(rd)
}

/// A single to a double (`to_double`), or a double to a single.
pub fn fcvt(to_double: bool, rd: u8, rn: u8) -> u32 {
    (if to_double { 0x1e22_c000 } else { 0x1e62_4000 }) | r(rn) << 5 | r(rd)
}

/// A signed integer in a general register (64 bits if `wide`) to a float.
pub fn scvtf(wide: bool, double: bool, rd: u8, rn: u8) -> u32 {
    sf(wide) | 0x1e22_0000 | ty(double) | r(rn) << 5 | r(rd)
}

/// A float to a signed integer in a general register, cut off toward zero; what does
/// not fit is the largest or the smallest integer, and what is not a number is zero.
pub fn fcvtzs(wide: bool, double: bool, rd: u8, rn: u8) -> u32 {
    sf(wide) | 0x1e38_0000 | ty(double) | r(rn) << 5 | r(rd)
}

/// The bits of a general register to a vector register's low element (64 bits if
/// `wide`, else 32), the rest of it zero; and the other way.
pub fn fmov_to_fp(wide: bool, rd: u8, rn: u8) -> u32 {
    (if wide { 0x9e67_0000 } else { 0x1e27_0000 }) | r(rn) << 5 | r(rd)
}

pub fn fmov_from_fp(wide: bool, rd: u8, rn: u8) -> u32 {
    (if wide { 0x9e66_0000 } else { 0x1e26_0000 }) | r(rn) << 5 | r(rd)
}

/// The low element of a vector register to another's, the rest of that one zero.
pub fn fmov(double: bool, rd: u8, rn: u8) -> u32 {
    0x1e20_4000 | ty(double) | r(rn) << 5 | r(rd)
}

/// The low element of a vector register to another's, the rest of that one kept.
pub fn ins_low(double: bool, rd: u8, rn: u8) -> u32 {
    (if double { 0x6e08_0400 } else { 0x6e04_0400 }) | r(rn) << 5 | r(rd)
}

/// The low 64-bit element of a vector register to another's upper one, the lower
/// half of that one kept.
pub fn ins_high(rd: u8, rn: u8) -> u32 {
    0x6e18_0400 | r(rn) << 5 | r(rd)
}

/// The logic of all 128 bits of two vector registers. `Bic` is `rn` and not `rm`.
#[derive(Clone, Copy)]
pub enum VLogic {
    And = 0x4e20_1c00,
    Bic = 0x4e60_1c00,
    Orr = 0x4ea0_1c00,
    /// The first, or what the second is not (ORN; R309).
    Orn = 0x4ee0_1c00,
    Eor = 0x6e20_1c00,
}

pub fn vlogic(op: VLogic, rd: u8, rn: u8, rm: u8) -> u32 {
    op as u32 | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// The 64-bit element above the lowest of a vector register, from a general register
/// (the lowest kept) and to one.
pub fn ins_high_from(rd: u8, rn: u8) -> u32 {
    0x4e18_1c00 | r(rn) << 5 | r(rd)
}

pub fn high_to(rd: u8, rn: u8) -> u32 {
    0x4e18_3c00 | r(rn) << 5 | r(rd)
}

/// How much of a vector register a load or a store is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FpSize {
    S,
    D,
    Q,
}

/// A load (the rest of the register zero) or a store of a vector register at the sum
/// of two general registers.
pub fn fp_mem(size: FpSize, load: bool, rt: u8, rn: u8, rm: u8) -> u32 {
    let form = match size {
        FpSize::S => 0xbc20_6800,
        FpSize::D => 0xfc20_6800,
        FpSize::Q => 0x3ca0_6800,
    };
    form | (load as u32) << 22 | r(rm) << 16 | r(rn) << 5 | r(rt)
}

/// The same at a register and a constant: a multiple of the size and less than 4096
/// of them (`scaled`), or from -256 to 255.
pub fn fp_mem_imm(size: FpSize, load: bool, rt: u8, rn: u8, offset: i32, scaled: bool) -> u32 {
    let (form, scale) = match size {
        FpSize::S => (0xbc00_0000u32, 2),
        FpSize::D => (0xfc00_0000, 3),
        FpSize::Q => (0x3c80_0000, 4),
    };
    let at = if scaled {
        debug_assert!(reaches_scaled(scale, offset as i64));
        0x0100_0000 | (offset as u32 >> scale) << 10
    } else {
        debug_assert!((-256..256).contains(&offset));
        (offset as u32 & 0x1ff) << 12
    };
    form | at | (load as u32) << 22 | r(rn) << 5 | r(rt)
}

/// The size of the elements a vector instruction works on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    B = 0,
    H = 1,
    S = 2,
    D = 3,
}

/// The vector instructions of whole numbers with two operands, element by element:
/// sum, difference, all ones where equal, all ones where the first is the greater
/// (signed); and the ones that lay elements side by side: ZIP1 and ZIP2 take the
/// lower and the upper halves of both in turn, UZP1 and UZP2 the even and the odd
/// elements of the first and then of the second.
#[derive(Clone, Copy)]
pub enum V3 {
    Add = 0x4e20_8400,
    Sub = 0x6e20_8400,
    Cmeq = 0x6e20_8c00,
    Cmgt = 0x4e20_3400,
    Zip1 = 0x4e00_3800,
    Zip2 = 0x4e00_7800,
    Uzp1 = 0x4e00_1800,
    Uzp2 = 0x4e00_5800,
    /// The even elements of the two, in turn (TRN1).
    Trn1 = 0x4e00_2800,
    /// The odd elements of the two, in turn (TRN2).
    Trn2 = 0x4e00_6800,
    /// The smaller and the larger of each pair, unsigned.
    Umin = 0x6e20_6c00,
    Umax = 0x6e20_6400,
    /// And signed.
    Smin = 0x4e20_6c00,
    Smax = 0x4e20_6400,
    /// Sums and differences that stop at the largest and the smallest, signed and
    /// unsigned (R129).
    Sqadd = 0x4e20_0c00,
    Uqadd = 0x6e20_0c00,
    Sqsub = 0x4e20_2c00,
    Uqsub = 0x6e20_2c00,
    /// The mean of each pair, unsigned, rounded up.
    Urhadd = 0x6e20_1400,
    /// The lower half of each product.
    Mul = 0x4e20_9c00,
    /// Each element moved by the count in the low byte of the other's, left if
    /// that is positive and right by its negative if not: without the sign, and
    /// with it. At the element's width and over, nothing is left (or the sign).
    Ushl = 0x6e20_4400,
    Sshl = 0x4e20_4400,
}

/// The absolute value of each element (ABS).
pub fn vabs(lane: Lane, rd: u8, rn: u8) -> u32 {
    0x4e20_b800 | (lane as u32) << 22 | r(rn) << 5 | r(rd)
}

pub fn vec3(op: V3, lane: Lane, rd: u8, rn: u8, rm: u8) -> u32 {
    op as u32 | (lane as u32) << 22 | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// The lower halves of two 64-bit elements, as two of 32 bits in the lower half of
/// the register written (the rest zero).
pub fn xtn_2d(rd: u8, rn: u8) -> u32 {
    0x0ea1_2800 | r(rn) << 5 | r(rd)
}

/// The two 64-bit products of the two lower 32-bit elements of each, unsigned.
pub fn umull_2d(rd: u8, rn: u8, rm: u8) -> u32 {
    0x2ea0_c000 | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// 32-bit element `j` of `rn` to element `i` of `rd`, the rest of it kept; and to all
/// four of `rd`.
pub fn ins_s(rd: u8, i: u32, rn: u8, j: u32) -> u32 {
    0x6e00_0400 | (i << 3 | 4) << 16 | j << 13 | r(rn) << 5 | r(rd)
}

/// 16-bit element `j` of `rn` to element `i` of `rd`, the rest of it kept (R274).
pub fn ins_h(rd: u8, i: u32, rn: u8, j: u32) -> u32 {
    0x6e00_0400 | (i << 2 | 2) << 16 | j << 12 | r(rn) << 5 | r(rd)
}

/// 64-bit element `j` of `rn` to element `i` of `rd`, the other kept (R204).
pub fn ins_d(rd: u8, i: u32, rn: u8, j: u32) -> u32 {
    0x6e00_0400 | (i << 4 | 8) << 16 | j << 14 | r(rn) << 5 | r(rd)
}

/// A general register to element `i` of `rd`, of 32 bits or of 64, the rest kept
/// (R204).
pub fn ins_from(wide: bool, rd: u8, i: u32, rn: u8) -> u32 {
    0x4e00_1c00 | (if wide { i << 4 | 8 } else { i << 3 | 4 }) << 16 | r(rn) << 5 | r(rd)
}

/// Every element of `rd` the lowest element of `rn` (DUP of an element).
pub fn dup_low(lane: Lane, rd: u8, rn: u8) -> u32 {
    0x4e00_0400 | 1 << (16 + lane as u32) | r(rn) << 5 | r(rd)
}

/// Every element of `rd` the low bits of the general register `rn` (DUP of a
/// general register).
pub fn dup_from(lane: Lane, rd: u8, rn: u8) -> u32 {
    0x4e00_0c00 | 1 << (16 + lane as u32) | r(rn) << 5 | r(rd)
}

/// The two elements of 32 bits in each half changed round (REV64).
pub fn rev64_s(rd: u8, rn: u8) -> u32 {
    0x4ea0_0800 | r(rn) << 5 | r(rd)
}

pub fn dup_s(rd: u8, rn: u8, j: u32) -> u32 {
    0x4e00_0400 | (j << 3 | 4) << 16 | r(rn) << 5 | r(rd)
}

/// Every element shifted by a constant: to the right without and with its sign (by
/// 1 to the element's width), and to the left (by less than the width).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VShift {
    Ushr,
    Sshr,
    Shl,
    /// To the right without its sign, and added to what the register written held.
    Usra,
}

pub fn vshift(op: VShift, lane: Lane, rd: u8, rn: u8, by: u32) -> u32 {
    let bits = 8 << lane as u32;
    let (form, field) = match op {
        VShift::Ushr => (0x6f00_0400, 2 * bits - by),
        VShift::Sshr => (0x4f00_0400, 2 * bits - by),
        VShift::Shl => (0x4f00_5400, bits + by),
        VShift::Usra => (0x6f00_1400, 2 * bits - by),
    };
    form | field << 16 | r(rn) << 5 | r(rd)
}

/// Byte `i` of a vector register to a general one, the rest of that one zero.
pub fn umov_b(rd: u8, rn: u8, i: u32) -> u32 {
    0x0e00_3c00 | (i << 1 | 1) << 16 | r(rn) << 5 | r(rd)
}

/// (R287.) The same of a half (16 bits), of a single (32) and of a double (64).
pub fn umov_h(rd: u8, rn: u8, i: u32) -> u32 {
    0x0e00_3c00 | (i << 2 | 2) << 16 | r(rn) << 5 | r(rd)
}

pub fn umov_s(rd: u8, rn: u8, i: u32) -> u32 {
    0x0e00_3c00 | (i << 3 | 4) << 16 | r(rn) << 5 | r(rd)
}

pub fn umov_d(rd: u8, rn: u8, i: u32) -> u32 {
    0x4e00_3c00 | (i << 4 | 8) << 16 | r(rn) << 5 | r(rd)
}

/// Sixteen bytes from byte `from` of `rn` followed by `rm`: a move of the whole
/// register by bytes, with what comes in from the other.
/// Arm's AES: a round's key, rows and bytes for encryption (E) and decryption (D),
/// on the register written with `rn` as the key; and the columns mixed (Mc, Imc),
/// of `rn` into `rd`.
#[derive(Clone, Copy)]
pub enum Aes {
    E = 0x4e28_4800,
    D = 0x4e28_5800,
    Mc = 0x4e28_6800,
    Imc = 0x4e28_7800,
}

pub fn aes(op: Aes, rd: u8, rn: u8) -> u32 {
    op as u32 | r(rn) << 5 | r(rd)
}

/// The product as polynomials of the lower 64 bits of two vector registers (PMULL),
/// or of their upper 64 (PMULL2): 128 bits.
pub fn pmull(upper: bool, rd: u8, rn: u8, rm: u8) -> u32 {
    0x0ee0_e000 | (upper as u32) << 30 | r(rm) << 16 | r(rn) << 5 | r(rd)
}

/// Every byte of a vector register made the constant (MOVI).
pub fn movi_16b(rd: u8, byte: u8) -> u32 {
    0x4f00_e400 | (byte as u32 >> 5) << 16 | (byte as u32 & 31) << 5 | r(rd)
}

/// Each byte of `rd` is the byte of `table` that the byte of `index` numbers, or
/// nothing if that is 16 or more (TBL with one register as the table).
pub fn tbl(rd: u8, table: u8, index: u8) -> u32 {
    0x4e00_0000 | r(index) << 16 | r(table) << 5 | r(rd)
}

/// How many bits are set in each of the lower eight bytes (CNT), and those eight
/// bytes' sum in the lowest byte, the rest zero (ADDV).
pub fn cnt_8b(rd: u8, rn: u8) -> u32 {
    0x0e20_5800 | r(rn) << 5 | r(rd)
}

pub fn addv_8b(rd: u8, rn: u8) -> u32 {
    0x0e31_b800 | r(rn) << 5 | r(rd)
}

/// The same with two registers as the table, `table` and the one after it: the
/// bytes 0 to 31, nothing at 32 or more.
pub fn tbl2(rd: u8, table: u8, index: u8) -> u32 {
    0x4e00_2000 | r(index) << 16 | r(table) << 5 | r(rd)
}

pub fn ext(rd: u8, rn: u8, rm: u8, from: u32) -> u32 {
    debug_assert!(from < 16);
    0x6e00_0000 | r(rm) << 16 | from << 11 | r(rn) << 5 | r(rd)
}

/// A store of the lower halves of two vector registers, and a load of all of two, at a
/// register (31: the stack pointer) and a constant that is a multiple of their size.
pub fn stp_d(rt: u8, rt2: u8, rn: u8, offset: u32) -> u32 {
    debug_assert!(offset % 8 == 0 && offset < 512);
    0x6d00_0000 | offset / 8 << 15 | r(rt2) << 10 | r(rn) << 5 | r(rt)
}

/// A load of two general registers' 64 bits, side by side at a register and a
/// constant that is a multiple of eight (R194).
pub fn ldp_x(rt: u8, rt2: u8, rn: u8, offset: u32) -> u32 {
    debug_assert!(offset % 8 == 0 && offset < 512);
    0xa940_0000 | offset / 8 << 15 | r(rt2) << 10 | r(rn) << 5 | r(rt)
}

pub fn ldp_q(rt: u8, rt2: u8, rn: u8, offset: u32) -> u32 {
    debug_assert!(offset % 16 == 0 && offset < 1024);
    0xad40_0000 | offset / 16 << 15 | r(rt2) << 10 | r(rn) << 5 | r(rt)
}

/// A store of all of two vector registers, `rt` at the lower address (R241).
pub fn stp_q(rt: u8, rt2: u8, rn: u8, offset: u32) -> u32 {
    debug_assert!(offset % 16 == 0 && offset < 1024);
    0xad00_0000 | offset / 16 << 15 | r(rt2) << 10 | r(rn) << 5 | r(rt)
}

/// A store of two general registers' 64 bits, `rt` the lower, at a register less 16,
/// the register left there if the store is made; and a load of two at a register,
/// 16 added to it after.
pub fn stp_x_pre(rt: u8, rt2: u8, rn: u8) -> u32 {
    0xa9bf_0000 | r(rt2) << 10 | r(rn) << 5 | r(rt)
}

pub fn ldp_x_post(rt: u8, rt2: u8, rn: u8) -> u32 {
    debug_assert!(rt != rt2);
    0xa8c1_0000 | r(rt2) << 10 | r(rn) << 5 | r(rt)
}

/// A compare of a register with the negative of a small constant if the condition
/// holds; else the flags are `nzcv`.
pub fn ccmn_imm(wide: bool, rn: u8, imm: u32, nzcv: u32, cond: Cond) -> u32 {
    sf(wide) | 0x3a40_0800 | imm << 16 | (cond as u32) << 12 | r(rn) << 5 | nzcv
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each line: what this file gives, and what `clang -c` gave for the instruction
    /// named (Apple clang, 2026-11-24; `otool -t` for the bits).
    #[test]
    fn the_bits_are_the_assemblers() {
        let cases: &[(u32, u32, &str)] = &[
            (movz(true, 5, 0x1234, 0), 0xd2824685, "movz x5, #0x1234"),
            (vfmax(true, 19, 16, 18), 0x4e72f613, "fmax v19.2d, v16.2d, v18.2d"),
            (vfmax(false, 3, 4, 5), 0x4e25f483, "fmax v3.4s, v4.4s, v5.4s"),
            // (clang -march=armv8.3-a, 2026-11-26.)
            (casal(true, 25, 3, 17), 0xc8f9fe23, "casal x25, x3, [x17]"),
            (DMB_ISH, 0xd5033bbf, "dmb ish"),
            (casal(false, 25, 3, 17), 0x88f9fe23, "casal w25, w3, [x17]"),
            (swpal(true, 3, 25, 17), 0xf8e38239, "swpal x3, x25, [x17]"),
            (swpal(false, 3, 25, 17), 0xb8e38239, "swpal w3, w25, [x17]"),
            (atomic(true, Atomic::Add, 3, 25, 17), 0xf8e30239, "ldaddal x3, x25, [x17]"),
            (atomic(false, Atomic::Clear, 3, 25, 17), 0xb8e31239, "ldclral w3, w25, [x17]"),
            (atomic(true, Atomic::Eor, 3, 25, 17), 0xf8e32239, "ldeoral x3, x25, [x17]"),
            (atomic(false, Atomic::Set, 3, 25, 17), 0xb8e33239, "ldsetal w3, w25, [x17]"),
            (csel(true, 0, 0, 25, Cond::Eq), 0x9a990000, "csel x0, x0, x25, eq"),
            (movz(true, 5, 0x1234, 16), 0xd2a24685, "movz x5, #0x1234, lsl #16"),
            (movz(true, 17, 0xffff, 48), 0xd2fffff1, "movz x17, #0xffff, lsl #48"),
            (movk(true, 5, 0xabcd, 32), 0xf2d579a5, "movk x5, #0xabcd, lsl #32"),
            (movn(true, 3, 0, 0), 0x92800003, "movn x3, #0"),
            (movz(false, 9, 7, 0), 0x528000e9, "movz w9, #7"),
            (mov(true, 3, 14), 0xaa0e03e3, "mov x3, x14"),
            (mov(false, 3, 14), 0x2a0e03e3, "mov w3, w14"),
            (arith(true, false, false, 1, 2, 3, 0), 0x8b030041, "add x1, x2, x3"),
            (arith(false, false, false, 1, 2, 3, 0), 0x0b030041, "add w1, w2, w3"),
            (arith(true, false, false, 16, 4, 9, 3), 0x8b090c90, "add x16, x4, x9, lsl #3"),
            (arith(true, true, false, 1, 2, 3, 0), 0xcb030041, "sub x1, x2, x3"),
            (arith(false, true, false, 15, 0, 7, 0), 0x4b07000f, "sub w15, w0, w7"),
            (arith(true, false, true, 1, 2, 3, 0), 0xab030041, "adds x1, x2, x3"),
            (arith(false, false, true, 1, 2, 3, 0), 0x2b030041, "adds w1, w2, w3"),
            (arith(true, true, true, 1, 2, 3, 0), 0xeb030041, "subs x1, x2, x3"),
            (arith(false, true, true, 1, 2, 3, 0), 0x6b030041, "subs w1, w2, w3"),
            (arith(true, true, true, ZR, 2, 3, 0), 0xeb03005f, "cmp x2, x3"),
            (arith(false, true, true, ZR, 2, 3, 0), 0x6b03005f, "cmp w2, w3"),
            (arith_imm(true, false, false, 1, 2, 0xfff, false), 0x913ffc41, "add x1, x2, #0xfff"),
            (arith_imm(true, false, false, 1, 2, 5, true), 0x91401441, "add x1, x2, #0x5, lsl #12"),
            (arith_imm(true, true, false, 1, 2, 1, false), 0xd1000441, "sub x1, x2, #1"),
            (arith_imm(false, true, false, 1, 2, 1, false), 0x51000441, "sub w1, w2, #1"),
            (arith_imm(true, false, true, 1, 2, 8, false), 0xb1002041, "adds x1, x2, #8"),
            (arith_imm(false, false, true, 1, 2, 8, false), 0x31002041, "adds w1, w2, #8"),
            (arith_imm(true, true, true, 1, 2, 8, false), 0xf1002041, "subs x1, x2, #8"),
            (arith_imm(false, true, true, 1, 2, 8, false), 0x71002041, "subs w1, w2, #8"),
            (arith_imm(true, true, true, ZR, 2, 8, false), 0xf100205f, "cmp x2, #8"),
            (arith_imm(false, true, true, ZR, 2, 0x123, false), 0x71048c5f, "cmp w2, #0x123"),
            (logic(true, Logic::And, 1, 2, 3), 0x8a030041, "and x1, x2, x3"),
            (logic(false, Logic::And, 1, 2, 3), 0x0a030041, "and w1, w2, w3"),
            (logic(true, Logic::Orr, 1, 2, 3), 0xaa030041, "orr x1, x2, x3"),
            (logic(false, Logic::Orr, 1, 2, 3), 0x2a030041, "orr w1, w2, w3"),
            (logic(true, Logic::Eor, 1, 2, 3), 0xca030041, "eor x1, x2, x3"),
            (logic(false, Logic::Eor, 1, 2, 3), 0x4a030041, "eor w1, w2, w3"),
            (logic(true, Logic::Ands, 1, 2, 3), 0xea030041, "ands x1, x2, x3"),
            (logic(false, Logic::Ands, 1, 2, 3), 0x6a030041, "ands w1, w2, w3"),
            (logic(true, Logic::Ands, ZR, 2, 3), 0xea03005f, "tst x2, x3"),
            (logic(false, Logic::Ands, ZR, 2, 3), 0x6a03005f, "tst w2, w3"),
            (mvn(true, 1, 3), 0xaa2303e1, "mvn x1, x3"),
            (bic(true, 1, 2, 3), 0x8a230041, "bic x1, x2, x3"),
            (bic(false, 1, 2, 3), 0x0a230041, "bic w1, w2, w3"),
            (bics(true, 1, 2, 3), 0xea230041, "bics x1, x2, x3"),
            (fmadd(true, false, false, 16, 1, 2, 3), 0x1f420c30, "fmadd d16, d1, d2, d3"),
            (fmadd(false, false, true, 16, 1, 2, 3), 0x1f028c30, "fmsub s16, s1, s2, s3"),
            (fmadd(true, true, false, 16, 1, 2, 3), 0x1f620c30, "fnmadd d16, d1, d2, d3"),
            (fmadd(true, true, true, 16, 1, 2, 3), 0x1f628c30, "fnmsub d16, d1, d2, d3"),
            (mvn(false, 1, 3), 0x2a2303e1, "mvn w1, w3"),
            (arith(true, true, false, 1, ZR, 3, 0), 0xcb0303e1, "neg x1, x3"),
            (mem_reg(Size::X, Mem::Load, 1, 20, 17), 0xf8716a81, "ldr x1, [x20, x17]"),
            (mem_reg(Size::W, Mem::Load, 1, 20, 17), 0xb8716a81, "ldr w1, [x20, x17]"),
            (mem_reg(Size::H, Mem::Load, 1, 20, 17), 0x78716a81, "ldrh w1, [x20, x17]"),
            (mem_reg(Size::B, Mem::Load, 1, 20, 17), 0x38716a81, "ldrb w1, [x20, x17]"),
            (mem_reg(Size::X, Mem::Store, 1, 20, 17), 0xf8316a81, "str x1, [x20, x17]"),
            (mem_reg(Size::W, Mem::Store, 1, 20, 17), 0xb8316a81, "str w1, [x20, x17]"),
            (mem_reg(Size::H, Mem::Store, 1, 20, 17), 0x78316a81, "strh w1, [x20, x17]"),
            (mem_reg(Size::B, Mem::Store, 1, 20, 17), 0x38316a81, "strb w1, [x20, x17]"),
            (mem_reg(Size::W, Mem::LoadSigned, 1, 20, 17), 0xb8b16a81, "ldrsw x1, [x20, x17]"),
            (mem_reg(Size::H, Mem::LoadSigned, 1, 20, 17), 0x78b16a81, "ldrsh x1, [x20, x17]"),
            (mem_reg(Size::B, Mem::LoadSigned, 1, 20, 17), 0x38b16a81, "ldrsb x1, [x20, x17]"),
            (mem_imm(Size::X, Mem::Load, 1, 19, 0x88), 0xf9404661, "ldr x1, [x19, #0x88]"),
            (mem_imm(Size::X, Mem::Store, 1, 19, 0x88), 0xf9004661, "str x1, [x19, #0x88]"),
            (mem_imm(Size::W, Mem::Load, 1, 19, 0x84), 0xb9408661, "ldr w1, [x19, #0x84]"),
            (mem_imm(Size::W, Mem::Store, 1, 19, 0x84), 0xb9008661, "str w1, [x19, #0x84]"),
            (lsl(true, 1, 2, 5), 0xd37be841, "lsl x1, x2, #5"),
            (lsl(false, 1, 2, 5), 0x531b6841, "lsl w1, w2, #5"),
            (lsr(true, 1, 2, 5), 0xd345fc41, "lsr x1, x2, #5"),
            (lsr(false, 1, 2, 5), 0x53057c41, "lsr w1, w2, #5"),
            (asr(true, 1, 2, 5), 0x9345fc41, "asr x1, x2, #5"),
            (asr(false, 1, 2, 5), 0x13057c41, "asr w1, w2, #5"),
            (sxt(true, 1, 2, 32), 0x93407c41, "sxtw x1, w2"),
            (sxt(true, 1, 2, 8), 0x93401c41, "sxtb x1, w2"),
            (sxt(true, 1, 2, 16), 0x93403c41, "sxth x1, w2"),
            (sxt(false, 1, 2, 8), 0x13001c41, "sxtb w1, w2"),
            (sxt(false, 1, 2, 16), 0x13003c41, "sxth w1, w2"),
            (uxt(1, 2, 8), 0x53001c41, "uxtb w1, w2"),
            (uxt(1, 2, 16), 0x53003c41, "uxth w1, w2"),
            (mul(true, 1, 2, 3), 0x9b037c41, "mul x1, x2, x3"),
            (mul(false, 1, 2, 3), 0x1b037c41, "mul w1, w2, w3"),
            (b(0x40), 0x14000040, "b .+0x100"),
            (b(-0x10), 0x17fffff0, "b .-0x40"),
            (b_cond(Cond::Eq, 8), 0x54000100, "b.eq .+0x20"),
            (b_cond(Cond::Ne, -8), 0x54ffff01, "b.ne .-0x20"),
            (b_cond(Cond::Lo, 2), 0x54000043, "b.lo .+8"),
            (b_cond(Cond::Gt, 0x400), 0x5400800c, "b.gt .+0x1000"),
            (cbz(true, false, 3, 4), 0xb4000083, "cbz x3, .+0x10"),
            (cbz(false, true, 3, -4), 0x35ffff83, "cbnz w3, .-0x10"),
            (br(16), 0xd61f0200, "br x16"),
            (shift_reg(true, Shift::Lsl, 1, 2, 3), 0x9ac32041, "lslv x1, x2, x3"),
            (shift_reg(false, Shift::Lsl, 1, 2, 3), 0x1ac32041, "lslv w1, w2, w3"),
            (shift_reg(true, Shift::Lsr, 1, 2, 3), 0x9ac32441, "lsrv x1, x2, x3"),
            (shift_reg(false, Shift::Lsr, 1, 2, 3), 0x1ac32441, "lsrv w1, w2, w3"),
            (shift_reg(true, Shift::Asr, 1, 2, 3), 0x9ac32841, "asrv x1, x2, x3"),
            (shift_reg(false, Shift::Asr, 1, 2, 3), 0x1ac32841, "asrv w1, w2, w3"),
            (shift_reg(true, Shift::Ror, 1, 2, 3), 0x9ac32c41, "rorv x1, x2, x3"),
            (shift_reg(false, Shift::Ror, 1, 2, 3), 0x1ac32c41, "rorv w1, w2, w3"),
            (ror(true, 1, 2, 13), 0x93c23441, "ror x1, x2, #13"),
            (ror(false, 1, 2, 7), 0x13821c41, "ror w1, w2, #7"),
            (clz(true, 1, 2), 0xdac01041, "clz x1, x2"),
            (clz(false, 1, 2), 0x5ac01041, "clz w1, w2"),
            (rbit(true, 1, 2), 0xdac00041, "rbit x1, x2"),
            (rbit(false, 1, 2), 0x5ac00041, "rbit w1, w2"),
            (bfi(1, 29, 0, 8), 0xb3401fa1, "bfi x1, x29, #0, #8"),
            (bfi(1, 29, 8, 8), 0xb3781fa1, "bfi x1, x29, #8, #8"),
            (bfi(1, 29, 0, 16), 0xb3403fa1, "bfi x1, x29, #0, #16"),
            (arith(false, true, true, 1, ZR, 3, 0), 0x6b0303e1, "negs w1, w3"),
            (arith(true, true, true, 1, ZR, 3, 0), 0xeb0303e1, "negs x1, x3"),
            (arith(false, true, false, 17, ZR, 1, 0), 0x4b0103f1, "neg w17, w1"),
            (lsl(false, 29, 1, 24), 0x53081c3d, "lsl w29, w1, #24"),
            (lsr(false, 29, 29, 16), 0x53107fbd, "lsr w29, w29, #16"),
            (arith(false, false, true, 29, 29, 30, 0), 0x2b1e03bd, "adds w29, w29, w30"),
            (ubfx(16, 3, 8, 8), 0xd3483c70, "ubfx x16, x3, #8, #8"),
            (with_carry(true, false, 1, 2, 3), 0xba030041, "adcs x1, x2, x3"),
            (with_carry(false, false, 1, 2, 3), 0x3a030041, "adcs w1, w2, w3"),
            (with_carry(true, true, 1, 2, 3), 0xfa030041, "sbcs x1, x2, x3"),
            (with_carry(false, true, 1, 2, 3), 0x7a030041, "sbcs w1, w2, w3"),
            (mulh(false, 1, 2, 3), 0x9bc37c41, "umulh x1, x2, x3"),
            (mulh(true, 1, 2, 3), 0x9b437c41, "smulh x1, x2, x3"),
            (mull(false, 1, 2, 3), 0x9ba37c41, "umull x1, w2, w3"),
            (mull(true, 1, 2, 3), 0x9b237c41, "smull x1, w2, w3"),
            (div(true, false, 1, 2, 3), 0x9ac30841, "udiv x1, x2, x3"),
            (div(false, false, 1, 2, 3), 0x1ac30841, "udiv w1, w2, w3"),
            (div(true, true, 1, 2, 3), 0x9ac30c41, "sdiv x1, x2, x3"),
            (div(false, true, 1, 2, 3), 0x1ac30c41, "sdiv w1, w2, w3"),
            (msub(true, 1, 2, 3, 4), 0x9b039041, "msub x1, x2, x3, x4"),
            (msub(false, 1, 2, 3, 4), 0x1b039041, "msub w1, w2, w3, w4"),
            (rev(true, 1, 2), 0xdac00c41, "rev x1, x2"),
            (rev(false, 1, 2), 0x5ac00841, "rev w1, w2"),
            (sbfx(true, 1, 2, 8, 8), 0x93483c41, "sbfx x1, x2, #8, #8"),
            (sbfx(false, 1, 2, 8, 8), 0x13083c41, "sbfx w1, w2, #8, #8"),
            (arith_imm(false, true, true, ZR, 17, 1, false), 0x7100063f, "subs wzr, w17, #1"),
            (arith(true, true, true, ZR, ZR, 17, 0), 0xeb1103ff, "cmp xzr, x17"),
            (bfi(21, 17, 16, 1), 0xb3700235, "bfi x21, x17, #16, #1"),
            (cmp_asr(2, 0, 63), 0xeb80fc5f, "cmp x2, x0, asr #63"),
            (orr_lsl(29, 30, 2, 32), 0xaa0283dd, "orr x29, x30, x2, lsl #32"),
            (arith_imm(true, false, true, ZR, 3, 1, false), 0xb100047f, "cmn x3, #1"),
            (arith_imm(false, false, true, ZR, 3, 1, false), 0x3100047f, "cmn w3, #1"),
            (cbz(true, true, 2, 2), 0xb5000042, "cbnz x2, .+8"),
            (lsr(true, 26, 25, 32), 0xd360ff3a, "lsr x26, x25, #32"),
            (ubfx(17, 16, 0, 14), 0xd3403611, "ubfx x17, x16, #0, #14"),
            (ubfx(1, 2, 3, 5), 0xd3431c41, "ubfx x1, x2, #3, #5"),
            (arith(true, false, false, 17, 28, 17, 4), 0x8b111391, "add x17, x28, x17, lsl #4"),
            (mem_imm(Size::X, Mem::Load, 25, 17, 0), 0xf9400239, "ldr x25, [x17]"),
            (mem_imm(Size::X, Mem::Load, 26, 17, 8), 0xf940063a, "ldr x26, [x17, #8]"),
            (arith(true, true, true, ZR, 25, 16, 0), 0xeb10033f, "cmp x25, x16"),
            (mov(true, 28, 3), 0xaa0303fc, "mov x28, x3"),
            (adr(17, 0), 0x10000011, "l: adr x17, l"),
            (adr(17, -4), 0x10fffff1, "adr x17, .-4"),
            (adr(1, 0x1004), 0x10008021, "adr x1, .+0x1004"),
            (mem_imm(Size::X, Mem::Store, ZR, 19, 0xb8), 0xf9005e7f, "str xzr, [x19, #0xb8]"),
            (arith_imm(true, false, false, 27, 27, 64, false), 0x9101037b, "add x27, x27, #64"),
            (movz(true, 27, 0, 0), 0xd280001b, "mov x27, #0"),
            (ret(), 0xd65f03c0, "ret"),
            (csel(true, 1, 2, 3, Cond::Eq), 0x9a830041, "csel x1, x2, x3, eq"),
            (csel(false, 1, 2, 3, Cond::Lt), 0x1a83b041, "csel w1, w2, w3, lt"),
            (cset(false, 1, Cond::Hi), 0x1a9f97e1, "cset w1, hi"),
            (cset(true, 1, Cond::Vs), 0x9a9f77e1, "cset x1, vs"),
            (nop(), 0xd503201f, "nop"),
            (brk(), 0xd4200000, "brk #0"),
            // Floating point and vectors (Apple clang, 2026-11-25).
            (fp_arith(true, Fp::Add, 16, 1, 17), 0x1e712830, "fadd d16, d1, d17"),
            (fp_arith(false, Fp::Add, 16, 1, 17), 0x1e312830, "fadd s16, s1, s17"),
            (fp_arith(true, Fp::Sub, 3, 4, 5), 0x1e653883, "fsub d3, d4, d5"),
            (fp_arith(false, Fp::Mul, 31, 0, 15), 0x1e2f081f, "fmul s31, s0, s15"),
            (fp_arith(true, Fp::Div, 16, 15, 17), 0x1e7119f0, "fdiv d16, d15, d17"),
            (fsqrt(true, 16, 17), 0x1e61c230, "fsqrt d16, d17"),
            (fsqrt(false, 2, 3), 0x1e21c062, "fsqrt s2, s3"),
            (fcmp(true, 16, 16), 0x1e702200, "fcmp d16, d16"),
            (fcmp(false, 1, 17), 0x1e312020, "fcmp s1, s17"),
            (fccmp(true, 2, 2, 7, Cond::Vc), 0x1e627447, "fccmp d2, d2, #7, vc"),
            (fccmp(false, 1, 17, 7, Cond::Vc), 0x1e317427, "fccmp s1, s17, #7, vc"),
            (fcsel(true, 16, 1, 17, Cond::Mi), 0x1e714c30, "fcsel d16, d1, d17, mi"),
            (fcsel(false, 16, 1, 17, Cond::Gt), 0x1e31cc30, "fcsel s16, s1, s17, gt"),
            (fcvt(true, 16, 17), 0x1e22c230, "fcvt d16, s17"),
            (fcvt(false, 16, 3), 0x1e624070, "fcvt s16, d3"),
            (scvtf(false, true, 16, 5), 0x1e6200b0, "scvtf d16, w5"),
            (scvtf(true, true, 16, 5), 0x9e6200b0, "scvtf d16, x5"),
            (scvtf(false, false, 16, 16), 0x1e220210, "scvtf s16, w16"),
            (scvtf(true, false, 16, 16), 0x9e220210, "scvtf s16, x16"),
            (fcvtzs(false, true, 16, 3), 0x1e780070, "fcvtzs w16, d3"),
            (fcvtzs(true, true, 16, 3), 0x9e780070, "fcvtzs x16, d3"),
            (fcvtzs(false, false, 0, 17), 0x1e380220, "fcvtzs w0, s17"),
            (fcvtzs(true, false, 15, 17), 0x9e38022f, "fcvtzs x15, s17"),
            (fmov_to_fp(false, 3, 16), 0x1e270203, "fmov s3, w16"),
            (fmov_to_fp(true, 3, 9), 0x9e670123, "fmov d3, x9"),
            (fmov_from_fp(false, 9, 3), 0x1e260069, "fmov w9, s3"),
            (fmov_from_fp(true, 16, 15), 0x9e6601f0, "fmov x16, d15"),
            (fmov(true, 3, 4), 0x1e604083, "fmov d3, d4"),
            (fmov(false, 3, 4), 0x1e204083, "fmov s3, s4"),
            (ins_low(true, 1, 16), 0x6e080601, "mov v1.d[0], v16.d[0]"),
            (ins_low(false, 15, 16), 0x6e04060f, "mov v15.s[0], v16.s[0]"),
            (vlogic(VLogic::And, 1, 2, 17), 0x4e311c41, "and v1.16b, v2.16b, v17.16b"),
            (vlogic(VLogic::Bic, 1, 17, 1), 0x4e611e21, "bic v1.16b, v17.16b, v1.16b"),
            (vlogic(VLogic::Orr, 1, 2, 3), 0x4ea31c41, "orr v1.16b, v2.16b, v3.16b"),
            (vlogic(VLogic::Eor, 15, 15, 15), 0x6e2f1def, "eor v15.16b, v15.16b, v15.16b"),
            (fp_mem(FpSize::S, true, 3, 20, 17), 0xbc716a83, "ldr s3, [x20, x17]"),
            (fp_mem(FpSize::D, true, 3, 20, 17), 0xfc716a83, "ldr d3, [x20, x17]"),
            (fp_mem(FpSize::Q, true, 17, 20, 4), 0x3ce46a91, "ldr q17, [x20, x4]"),
            (fp_mem(FpSize::S, false, 3, 20, 17), 0xbc316a83, "str s3, [x20, x17]"),
            (fp_mem(FpSize::D, false, 15, 20, 17), 0xfc316a8f, "str d15, [x20, x17]"),
            (fp_mem(FpSize::Q, false, 3, 20, 4), 0x3ca46a83, "str q3, [x20, x4]"),
            (ccmn_imm(false, 16, 1, 1, Cond::Vc), 0x3a417a01, "ccmn w16, #1, #1, vc"),
            (fcmpe(true, 1, 2), 0x1e622030, "fcmpe d1, d2"),
            (ccmn_imm(true, 16, 1, 1, Cond::Vc), 0xba417a01, "ccmn x16, #1, #1, vc"),
            (vec3(V3::Add, Lane::B, 1, 1, 17), 0x4e318421, "add v1.16b, v1.16b, v17.16b"),
            (vec3(V3::Add, Lane::H, 1, 1, 2), 0x4e628421, "add v1.8h, v1.8h, v2.8h"),
            (vec3(V3::Add, Lane::S, 15, 15, 3), 0x4ea385ef, "add v15.4s, v15.4s, v3.4s"),
            (vec3(V3::Add, Lane::D, 1, 1, 2), 0x4ee28421, "add v1.2d, v1.2d, v2.2d"),
            (vec3(V3::Sub, Lane::S, 1, 1, 2), 0x6ea28421, "sub v1.4s, v1.4s, v2.4s"),
            (vec3(V3::Sub, Lane::D, 1, 1, 17), 0x6ef18421, "sub v1.2d, v1.2d, v17.2d"),
            (vec3(V3::Cmeq, Lane::B, 1, 1, 2), 0x6e228c21, "cmeq v1.16b, v1.16b, v2.16b"),
            (vec3(V3::Cmeq, Lane::S, 1, 1, 2), 0x6ea28c21, "cmeq v1.4s, v1.4s, v2.4s"),
            (vec3(V3::Cmgt, Lane::S, 1, 1, 2), 0x4ea23421, "cmgt v1.4s, v1.4s, v2.4s"),
            (vec3(V3::Cmgt, Lane::H, 1, 1, 17), 0x4e713421, "cmgt v1.8h, v1.8h, v17.8h"),
            (vec3(V3::Zip1, Lane::S, 1, 1, 2), 0x4e823821, "zip1 v1.4s, v1.4s, v2.4s"),
            (vec3(V3::Zip2, Lane::S, 1, 1, 2), 0x4e827821, "zip2 v1.4s, v1.4s, v2.4s"),
            (vec3(V3::Zip1, Lane::D, 1, 1, 2), 0x4ec23821, "zip1 v1.2d, v1.2d, v2.2d"),
            (vec3(V3::Zip2, Lane::B, 1, 1, 2), 0x4e027821, "zip2 v1.16b, v1.16b, v2.16b"),
            (vec3(V3::Uzp1, Lane::S, 1, 1, 2), 0x4e821821, "uzp1 v1.4s, v1.4s, v2.4s"),
            (vec3(V3::Uzp2, Lane::S, 1, 1, 17), 0x4e915821, "uzp2 v1.4s, v1.4s, v17.4s"),
            (xtn_2d(16, 1), 0x0ea12830, "xtn v16.2s, v1.2d"),
            (vec3(V3::Trn1, Lane::B, 1, 1, 2), 0x4e022821, "trn1 v1.16b, v1.16b, v2.16b"),
            (vec3(V3::Trn1, Lane::H, 16, 16, 16), 0x4e502a10, "trn1 v16.8h, v16.8h, v16.8h"),
            (tbl2(0, 17, 16), 0x4e102220, "tbl v0.16b, {v17.16b, v18.16b}, v16.16b"),
            (cnt_8b(16, 16), 0x0e205a10, "cnt v16.8b, v16.8b"),
            (addv_8b(16, 16), 0x0e31ba10, "addv b16, v16.8b"),
            (xtn_2d(17, 17), 0x0ea12a31, "xtn v17.2s, v17.2d"),
            (umull_2d(1, 16, 17), 0x2eb1c201, "umull v1.2d, v16.2s, v17.2s"),
            // (clang, 2026-12-14: R274.)
            (ins_h(16, 0, 2, 3), 0x6e023450, "mov v16.h[0], v2.h[3]"),
            (ins_h(16, 7, 17, 1), 0x6e1e1630, "mov v16.h[7], v17.h[1]"),
            (ins_h(1, 2, 2, 0), 0x6e0a0441, "mov v1.h[2], v2.h[0]"),
            (ins_h(3, 5, 18, 6), 0x6e166643, "mov v3.h[5], v18.h[6]"),
            (ins_s(16, 0, 2, 2), 0x6e044450, "mov v16.s[0], v2.s[2]"),
            (ins_s(16, 3, 17, 1), 0x6e1c2630, "mov v16.s[3], v17.s[1]"),
            (ins_s(1, 2, 2, 0), 0x6e140441, "mov v1.s[2], v2.s[0]"),
            (ins_d(16, 0, 2, 1), 0x6e084450, "mov v16.d[0], v2.d[1]"),
            (ins_d(1, 1, 17, 0), 0x6e180621, "mov v1.d[1], v17.d[0]"),
            (ins_from(false, 1, 2, 3), 0x4e141c61, "mov v1.s[2], w3"),
            (ins_from(false, 16, 0, 9), 0x4e041d30, "mov v16.s[0], w9"),
            (ins_from(true, 1, 1, 3), 0x4e181c61, "mov v1.d[1], x3"),
            (ins_from(true, 2, 0, 30), 0x4e081fc2, "mov v2.d[0], x30"),
            (dup_s(1, 2, 0), 0x4e040441, "dup v1.4s, v2.s[0]"),
            (dup_s(1, 17, 3), 0x4e1c0621, "dup v1.4s, v17.s[3]"),
            (vshift(VShift::Ushr, Lane::S, 1, 1, 7), 0x6f390421, "ushr v1.4s, v1.4s, #7"),
            (vshift(VShift::Ushr, Lane::B, 16, 3, 7), 0x6f090470, "ushr v16.16b, v3.16b, #7"),
            (vshift(VShift::Usra, Lane::H, 16, 16, 7), 0x6f191610, "usra v16.8h, v16.8h, #7"),
            (vshift(VShift::Usra, Lane::S, 16, 16, 14), 0x6f321610, "usra v16.4s, v16.4s, #14"),
            (vshift(VShift::Usra, Lane::D, 16, 16, 28), 0x6f641610, "usra v16.2d, v16.2d, #28"),
            (bl(5), 0x94000005, "bl .+20"),
            (ret_to(26), 0xd65f0340, "ret x26"),
            (umov_b(3, 16, 0), 0x0e013e03, "umov w3, v16.b[0]"),
            (umov_b(16, 16, 8), 0x0e113e10, "umov w16, v16.b[8]"),
            // (R287; Apple clang, 2026-12-15.)
            (umov_h(3, 16, 5), 0x0e163e03, "umov w3, v16.h[5]"),
            (umov_h(25, 1, 0), 0x0e023c39, "umov w25, v1.h[0]"),
            (umov_s(3, 16, 2), 0x0e143e03, "mov w3, v16.s[2]"),
            (umov_s(25, 1, 0), 0x0e043c39, "mov w25, v1.s[0]"),
            (umov_d(3, 16, 1), 0x4e183e03, "mov x3, v16.d[1]"),
            (umov_d(25, 1, 0), 0x4e083c39, "mov x25, v1.d[0]"),
            (arith(false, false, false, 3, 3, 16, 8), 0x0b102063, "add w3, w3, w16, lsl #8"),
            (vec3(V3::Umin, Lane::B, 1, 1, 2), 0x6e226c21, "umin v1.16b, v1.16b, v2.16b"),
            // R123, R125, R129: each beside what clang makes of its name.
            (vec3(V3::Sqadd, Lane::B, 1, 2, 3), 0x4e230c41, "sqadd v1.16b, v2.16b, v3.16b"),
            (vec3(V3::Uqadd, Lane::H, 1, 2, 3), 0x6e630c41, "uqadd v1.8h, v2.8h, v3.8h"),
            (vec3(V3::Sqsub, Lane::B, 1, 2, 3), 0x4e232c41, "sqsub v1.16b, v2.16b, v3.16b"),
            (vec3(V3::Uqsub, Lane::H, 1, 2, 3), 0x6e632c41, "uqsub v1.8h, v2.8h, v3.8h"),
            (vec3(V3::Urhadd, Lane::B, 1, 2, 3), 0x6e231441, "urhadd v1.16b, v2.16b, v3.16b"),
            (vec3(V3::Smin, Lane::H, 1, 2, 3), 0x4e636c41, "smin v1.8h, v2.8h, v3.8h"),
            (vec3(V3::Smax, Lane::S, 1, 2, 3), 0x4ea36441, "smax v1.4s, v2.4s, v3.4s"),
            (vec3(V3::Mul, Lane::H, 1, 2, 3), 0x4e639c41, "mul v1.8h, v2.8h, v3.8h"),
            (vabs(Lane::S, 1, 2), 0x4ea0b841, "abs v1.4s, v2.4s"),
            (aes(Aes::E, 16, 18), 0x4e284a50, "aese v16.16b, v18.16b"),
            (aes(Aes::Mc, 16, 16), 0x4e286a10, "aesmc v16.16b, v16.16b"),
            (aes(Aes::D, 16, 18), 0x4e285a50, "aesd v16.16b, v18.16b"),
            (aes(Aes::Imc, 16, 16), 0x4e287a10, "aesimc v16.16b, v16.16b"),
            (pmull(false, 1, 2, 3), 0x0ee3e041, "pmull v1.1q, v2.1d, v3.1d"),
            (pmull(true, 1, 2, 3), 0x4ee3e041, "pmull2 v1.1q, v2.2d, v3.2d"),
            (movi_16b(16, 0x8f), 0x4f04e5f0, "movi v16.16b, #0x8f"),
            (tbl(1, 2, 16), 0x4e100041, "tbl v1.16b, {v2.16b}, v16.16b"),
            (extr(false, 1, 2, 3, 7), 0x13831c41, "extr w1, w2, w3, #7"),
            (extr(true, 1, 2, 3, 9), 0x93c32441, "extr x1, x2, x3, #9"),
            (vec3(V3::Umax, Lane::B, 1, 1, 2), 0x6e226421, "umax v1.16b, v1.16b, v2.16b"),
            (vshift(VShift::Ushr, Lane::D, 1, 1, 32), 0x6f600421, "ushr v1.2d, v1.2d, #32"),
            (vshift(VShift::Ushr, Lane::H, 1, 1, 15), 0x6f110421, "ushr v1.8h, v1.8h, #15"),
            (vshift(VShift::Sshr, Lane::S, 1, 1, 31), 0x4f210421, "sshr v1.4s, v1.4s, #31"),
            (vshift(VShift::Sshr, Lane::H, 1, 1, 3), 0x4f1d0421, "sshr v1.8h, v1.8h, #3"),
            (vshift(VShift::Shl, Lane::S, 1, 1, 24), 0x4f385421, "shl v1.4s, v1.4s, #24"),
            (vshift(VShift::Shl, Lane::D, 1, 1, 63), 0x4f7f5421, "shl v1.2d, v1.2d, #63"),
            (vshift(VShift::Shl, Lane::H, 1, 1, 1), 0x4f115421, "shl v1.8h, v1.8h, #1"),
            // (Apple clang, -march=armv8.4-a.)
            (tbnz_top(27, 2), 0xb7f8005b, "tbnz x27, #63, .+8"),
            (tbnz_top(27, 100), 0xb7f80c9b, "tbnz x27, #63, .+400"),
            (ldapr(Size::B, 3, 24), 0x38bfc303, "ldaprb w3, [x24]"),
            (ldapr(Size::H, 3, 24), 0x78bfc303, "ldaprh w3, [x24]"),
            (ldapr(Size::W, 3, 24), 0xb8bfc303, "ldapr w3, [x24]"),
            (ldapr(Size::X, 15, 24), 0xf8bfc30f, "ldapr x15, [x24]"),
            (ldapr(Size::X, 24, 24), 0xf8bfc318, "ldapr x24, [x24]"),
            (stlr(Size::B, 3, 24), 0x089fff03, "stlrb w3, [x24]"),
            (stlr(Size::H, 3, 24), 0x489fff03, "stlrh w3, [x24]"),
            (stlr(Size::W, 3, 24), 0x889fff03, "stlr w3, [x24]"),
            (stlr(Size::X, 15, 24), 0xc89fff0f, "stlr x15, [x24]"),
            (ins_high_from(3, 30), 0x4e181fc3, "mov v3.d[1], x30"),
            (high_to(29, 3), 0x4e183c7d, "mov x29, v3.d[1]"),
            (ins_high(1, 17), 0x6e180621, "mov v1.d[1], v17.d[0]"),
            (ins_high(9, 2), 0x6e180449, "mov v9.d[1], v2.d[0]"),
            (ext(1, 1, 16, 3), 0x6e101821, "ext v1.16b, v1.16b, v16.16b, #3"),
            (ext(9, 16, 9, 12), 0x6e096209, "ext v9.16b, v16.16b, v9.16b, #12"),
            (stp_d(8, 9, 31, 96), 0x6d0627e8, "stp d8, d9, [sp, #96]"),
            (stp_d(14, 15, 31, 144), 0x6d093fee, "stp d14, d15, [sp, #144]"),
            (b_cond_bits(1, 5), 0x540000a1, "b.ne #20"),
            (arith(false, true, true, 20, 20, 21, 24), 0x6b156294, "subs w20, w20, w21, lsl #24"),
            (arith(false, false, true, 31, 31, 20, 24), 0x2b1463ff, "cmn wzr, w20, lsl #24"),
            (ldp_x(25, 26, 9, 0), 0xa9406939, "ldp x25, x26, [x9]"),
            (ldp_x(1, 2, 3, 504), 0xa95f8861, "ldp x1, x2, [x3, #504]"),
            (ldp_q(0, 1, 16, 0), 0xad400600, "ldp q0, q1, [x16]"),
            (stp_q(3, 17, 16, 0), 0xad004603, "stp q3, q17, [x16]"),
            (dup_low(Lane::B, 1, 2), 0x4e010441, "dup v1.16b, v2.b[0]"),
            (dup_low(Lane::D, 17, 3), 0x4e080471, "dup v17.2d, v3.d[0]"),
            (dup_from(Lane::B, 1, 29), 0x4e010fa1, "dup v1.16b, w29"),
            (dup_from(Lane::D, 9, 29), 0x4e080fa9, "dup v9.2d, x29"),
            (ldp_q(14, 15, 16, 224), 0xad473e0e, "ldp q14, q15, [x16, #224]"),
            (mem_imm(Size::X, Mem::Load, 16, 31, 160), 0xf94053f0, "ldr x16, [sp, #160]"),
            (mem_imm(Size::X, Mem::Store, 17, 31, 160), 0xf90053f1, "str x17, [sp, #160]"),
            (fcm(Fcm::Eq, true, 16, 1, 2), 0x5e62e430, "fcmeq d16, d1, d2"),
            (fcm(Fcm::Eq, false, 16, 1, 2), 0x5e22e430, "fcmeq s16, s1, s2"),
            (fcm(Fcm::Ge, true, 16, 17, 3), 0x7e63e630, "fcmge d16, d17, d3"),
            (fcm(Fcm::Gt, false, 16, 17, 3), 0x7ea3e630, "fcmgt s16, s17, s3"),
            (fcm(Fcm::Gt, true, 16, 2, 1), 0x7ee1e450, "fcmgt d16, d2, d1"),
            (vnot(16, 16), 0x6e205a10, "mvn v16.16b, v16.16b"),
            (bsl(16, 17, 3), 0x6e631e30, "bsl v16.16b, v17.16b, v3.16b"),
            // R300.
            (bit(3, 17, 19), 0x6eb31e23, "bit v3.16b, v17.16b, v19.16b"),
            (bif(20, 1, 19), 0x6ef31c34, "bif v20.16b, v1.16b, v19.16b"),
            (rev64_s(17, 3), 0x4ea00871, "rev64 v17.4s, v3.4s"),
            (tbnz(16, 12, 4), 0x37600090, "tbnz w16, #12, #16"),
            (mrs_fpsr(16), 0xd53b4430, "mrs x16, fpsr"),
            (msr_nzcv(16), 0xd51b4210, "msr nzcv, x16"),
            (msr_nzcv(2), 0xd51b4202, "msr nzcv, x2"),
            // R255 (Apple clang, 2026-12-11).
            (vfp(true, Fp::Add, 16, 1, 17), 0x4e71d430, "fadd v16.2d, v1.2d, v17.2d"),
            (vfp(false, Fp::Add, 16, 1, 17), 0x4e31d430, "fadd v16.4s, v1.4s, v17.4s"),
            (vfp(true, Fp::Sub, 16, 1, 17), 0x4ef1d430, "fsub v16.2d, v1.2d, v17.2d"),
            (vfp(false, Fp::Mul, 16, 1, 17), 0x6e31dc30, "fmul v16.4s, v1.4s, v17.4s"),
            (vfp(true, Fp::Mul, 16, 1, 17), 0x6e71dc30, "fmul v16.2d, v1.2d, v17.2d"),
            (vfp(true, Fp::Div, 16, 1, 17), 0x6e71fc30, "fdiv v16.2d, v1.2d, v17.2d"),
            (vfp(false, Fp::Div, 16, 1, 17), 0x6e31fc30, "fdiv v16.4s, v1.4s, v17.4s"),
            (vfsqrt(true, 16, 17), 0x6ee1fa30, "fsqrt v16.2d, v17.2d"),
            (vfsqrt(false, 16, 17), 0x6ea1fa30, "fsqrt v16.4s, v17.4s"),
            // R258 (Apple clang, 2026-12-12).
            (vfmla(true, false, 1, 2, 3), 0x4e63cc41, "fmla v1.2d, v2.2d, v3.2d"),
            (vfmla(false, false, 1, 2, 3), 0x4e23cc41, "fmla v1.4s, v2.4s, v3.4s"),
            (vfmla(true, true, 1, 2, 3), 0x4ee3cc41, "fmls v1.2d, v2.2d, v3.2d"),
            (vfmla(false, true, 1, 2, 3), 0x4ea3cc41, "fmls v1.4s, v2.4s, v3.4s"),
            (vfneg(true, 1, 2), 0x6ee0f841, "fneg v1.2d, v2.2d"),
            (vfneg(false, 1, 2), 0x6ea0f841, "fneg v1.4s, v2.4s"),
            (vfcm(Fcm::Eq, true, 16, 1, 17), 0x4e71e430, "fcmeq v16.2d, v1.2d, v17.2d"),
            (vfcm(Fcm::Ge, false, 16, 1, 17), 0x6e31e430, "fcmge v16.4s, v1.4s, v17.4s"),
            (vfcm(Fcm::Gt, true, 16, 1, 17), 0x6ef1e430, "fcmgt v16.2d, v1.2d, v17.2d"),
            (vfcm(Fcm::Gt, false, 16, 17, 1), 0x6ea1e630, "fcmgt v16.4s, v17.4s, v1.4s"),
            (fmax_across(true, 18, 16), 0x7e70fa12, "fmaxp d18, v16.2d"),
            // (R272; clang on the Mac, 2026-12-14.)
            (vfcvt(true, 0, 9), 0x0e617920, "fcvtl v0.2d, v9.2s"),
            (vfcvt(false, 0, 9), 0x0e616920, "fcvtn v0.2s, v9.2d"),
            (vfrint(Whole::Nearest, false, 0, 9), 0x4e218920, "frintn v0.4s, v9.4s"),
            (vfrint(Whole::Nearest, true, 0, 9), 0x4e618920, "frintn v0.2d, v9.2d"),
            (vfrint(Whole::Down, true, 0, 9), 0x4e619920, "frintm v0.2d, v9.2d"),
            (vfrint(Whole::Up, true, 0, 9), 0x4ee18920, "frintp v0.2d, v9.2d"),
            (vfrint(Whole::Cut, true, 0, 9), 0x4ee19920, "frintz v0.2d, v9.2d"),
            (vfrint(Whole::Said, true, 0, 9), 0x6e619920, "frintx v0.2d, v9.2d"),
            (vfrint(Whole::Said, false, 0, 9), 0x6e219920, "frintx v0.4s, v9.4s"),
            (frint(Whole::Nearest, true, 0, 9), 0x1e644120, "frintn d0, d9"),
            (frint(Whole::Nearest, false, 0, 9), 0x1e244120, "frintn s0, s9"),
            (frint(Whole::Down, true, 0, 9), 0x1e654120, "frintm d0, d9"),
            (frint(Whole::Up, true, 0, 9), 0x1e64c120, "frintp d0, d9"),
            (frint(Whole::Cut, true, 0, 9), 0x1e65c120, "frintz d0, d9"),
            (frint(Whole::Said, true, 0, 9), 0x1e674120, "frintx d0, d9"),
            (frint(Whole::Said, false, 0, 9), 0x1e274120, "frintx s0, s9"),
            (vfaddp(true, 0, 9, 17), 0x6e71d520, "faddp v0.2d, v9.2d, v17.2d"),
            (vfaddp(false, 0, 9, 17), 0x6e31d520, "faddp v0.4s, v9.4s, v17.4s"),
            (narrow(false, false, Lane::B, 0, 9), 0x0e214920, "sqxtn v0.8b, v9.8h"),
            (narrow(false, false, Lane::H, 0, 9), 0x0e614920, "sqxtn v0.4h, v9.4s"),
            (narrow(false, true, Lane::B, 0, 9), 0x4e214920, "sqxtn2 v0.16b, v9.8h"),
            (narrow(false, true, Lane::H, 0, 9), 0x4e614920, "sqxtn2 v0.8h, v9.4s"),
            (narrow(true, false, Lane::B, 0, 9), 0x2e212920, "sqxtun v0.8b, v9.8h"),
            (narrow(true, false, Lane::H, 0, 9), 0x2e612920, "sqxtun v0.4h, v9.4s"),
            (narrow(true, true, Lane::B, 0, 9), 0x6e212920, "sqxtun2 v0.16b, v9.8h"),
            (narrow(true, true, Lane::H, 0, 9), 0x6e612920, "sqxtun2 v0.8h, v9.4s"),
            (vec3(V3::Trn2, Lane::S, 0, 9, 17), 0x4e916920, "trn2 v0.4s, v9.4s, v17.4s"),
            (dup_low(Lane::D, 0, 9), 0x4e080520, "dup v0.2d, v9.d[0]"),
            (dup_from(Lane::D, 2, 9), 0x4e080d22, "dup v2.2d, x9"),
            (fmov_to_fp(true, 2, 9), 0x9e670122, "fmov d2, x9"),
            (fmax_across(false, 18, 16), 0x6e30fa12, "fmaxv s18, v16.4s"),
            (vshift(VShift::Sshr, Lane::D, 16, 5, 63), 0x4f4104b0, "sshr v16.2d, v5.2d, #63"),
            (vshift(VShift::Sshr, Lane::B, 16, 0, 7), 0x4f090410, "sshr v16.16b, v0.16b, #7"),
            // (Apple clang, 2026-12-14.)
            (tbz(25, 63, 2), 0xb6f80059, "tbz x25, #63, .+8"),
            (tbz(25, 31, 4), 0x36f80099, "tbz w25, #31, .+16"),
            (tbz(26, 63, 10), 0xb6f8015a, "tbz x26, #63, .+40"),
            (vec3(V3::Ushl, Lane::D, 1, 2, 18), 0x6ef24441, "ushl v1.2d, v2.2d, v18.2d"),
            (vec3(V3::Sshl, Lane::S, 16, 5, 18), 0x4eb244b0, "sshl v16.4s, v5.4s, v18.4s"),
            (vec3(V3::Ushl, Lane::H, 1, 2, 18), 0x6e724441, "ushl v1.8h, v2.8h, v18.8h"),
            (arith(true, true, false, 25, ZR, 25, 0), 0xcb1903f9, "neg x25, x25"),
            (dup_from(Lane::H, 18, 25), 0x4e020f32, "dup v18.8h, w25"),
            (dup_from(Lane::S, 18, 25), 0x4e040f32, "dup v18.4s, w25"),
            // R282.
            (movi_top(false, 18), 0x4f046412, "movi v18.4s, #0x80, lsl #24"),
            (movi_top(true, 16), 0x6f046410, "mvni v16.4s, #0x80, lsl #24"),
            (vscvtf(1, 17), 0x4e21da21, "scvtf v1.4s, v17.4s"),
            (vfcvtzs(16, 17), 0x4ea1ba30, "fcvtzs v16.4s, v17.4s"),
            (vlogic(VLogic::Bic, 2, 2, 18), 0x4e721c42, "bic v2.16b, v2.16b, v18.16b"),
        ];
        for (ours, theirs, name) in cases {
            assert_eq!(ours, theirs, "{name}: {ours:08x}, the assembler {theirs:08x}");
        }
        assert_eq!(cases.len(), 412);
    }

    #[test]
    fn a_condition_and_its_opposite() {
        use Cond::*;
        for (a, b) in [(Eq, Ne), (Hs, Lo), (Mi, Pl), (Vs, Vc), (Hi, Ls), (Ge, Lt), (Gt, Le)] {
            assert_eq!(a.not(), b);
            assert_eq!(b.not(), a);
        }
    }

    #[test]
    fn any_number_in_at_most_four_instructions() {
        let mut out = [0; 4];
        assert_eq!(mov_imm(5, 0, &mut out), 1);
        assert_eq!(out[0], movz(true, 5, 0, 0));
        assert_eq!(mov_imm(5, 0x1234, &mut out), 1);
        assert_eq!(out[0], 0xd2824685);
        // A part that is zero in the middle is passed over.
        assert_eq!(mov_imm(5, 0xabcd_0000_1234, &mut out), 2);
        assert_eq!(out[..2], [0xd2824685, 0xf2d579a5]);
        assert_eq!(mov_imm(7, 0x1111_2222_3333_4444, &mut out), 4);
        assert_eq!(out, [movz(true, 7, 0x4444, 0), movk(true, 7, 0x3333, 16), movk(true, 7, 0x2222, 32), movk(true, 7, 0x1111, 48)]);
        // The first that is not zero is the MOVZ, wherever it is.
        assert_eq!(mov_imm(5, 0x1234 << 16, &mut out), 1);
        assert_eq!(out[0], 0xd2a24685);
    }
}
