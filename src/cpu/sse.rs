//! SSE and SSE2: sixteen XMM registers and MXCSR.
//!
//! - An XMM register is two 64-bit words, low then high (`xmm[2i]` and `xmm[2i + 1]`).
//! - There are no MMX registers: a compiler for x86-64 does not use them. The forms of
//!   these opcodes that name one are not written.
//! - Floats are the host's. MXCSR's rounding mode is obeyed where a float becomes an
//!   integer, and not in arithmetic, which rounds to nearest. No exception is raised
//!   and MXCSR's six status bits stay as the program wrote them.
//! - Nothing checks that the memory operand of an aligned move is aligned.
//! - What the host's arithmetic does differently from x86 where a number is missing is
//!   done here by hand: see `far32`.
//!
//! All of it is as g64m has it, which is as the real CPU's traces have it.

use super::{sx, Run, Stop, ARITH, CF, PF, R, RDI, ZF};

const LOW32: u64 = 0xffff_ffff;

/// Is the second opcode byte one of this file's?
pub(super) fn is(op: u8) -> bool {
    matches!(op, 0x10..=0x17 | 0x28..=0x2f | 0x50..=0x7f | 0xc2..=0xc6 | 0xd0..=0xff | 0xae)
}

// ---- Packed integers, lane by lane ----------------------------------------------------

fn sxl(x: u64, w: u32) -> i64 {
    sx(x, w) as i64
}

/// How wide the lanes of an instruction are; 0 for one that is not lane by lane.
fn lane_w(op: u8) -> u32 {
    match op {
        0xfc | 0xf8 | 0xdc | 0xd8 | 0xec | 0xe8 | 0x74 | 0x64 | 0xda | 0xde | 0xe0 => 8,
        0xfd | 0xf9 | 0xdd | 0xd9 | 0xed | 0xe9 | 0x75 | 0x65 | 0xd5 | 0xe5 | 0xe4 | 0xea
        | 0xee | 0xe3 => 16,
        0xfe | 0xfa | 0x76 | 0x66 => 32,
        _ => 0,
    }
}

/// One lane: `x` and `y` are the lanes' bits, `w` their width (8, 16 or 32). The bits
/// above the lane in what comes back are not to be used.
fn lane(op: u8, x: u64, y: u64, w: u32) -> u64 {
    let m = (1u64 << w) - 1;
    let (a, b) = (sxl(x, w), sxl(y, w));
    let top = 1i64 << (w - 1);
    let s = match op {
        0xfc..=0xfe => return x + y,                              // PADD
        0xf8..=0xfa => return x + (m + 1 - y),                    // PSUB
        0xdc | 0xdd => return (x + y).min(m),                     // PADDUS
        0xd8 | 0xd9 => return x.saturating_sub(y),                // PSUBUS
        0xec | 0xed => a + b,                                     // PADDS
        0xe8 | 0xe9 => a - b,                                     // PSUBS
        0x74..=0x76 => return if x == y { m } else { 0 },         // PCMPEQ
        0x64..=0x66 => return if a > b { m } else { 0 },          // PCMPGT
        0xd5 => return (a * b) as u64,                            // PMULLW
        0xe5 => return ((a * b) >> 16) as u64,                    // PMULHW
        0xe4 => return x * y >> 16,                               // PMULHUW
        0xda => return x.min(y),                                  // PMINUB
        0xde => return x.max(y),                                  // PMAXUB
        0xea => return a.min(b) as u64,                           // PMINSW
        0xee => return a.max(b) as u64,                           // PMAXSW
        _ => return (x + y + 1) >> 1,                             // PAVG
    };
    s.clamp(-top, top - 1) as u64
}

/// A packed integer instruction on one 64-bit word; `None` for an opcode that is none.
fn pop64(op: u8, a: u64, b: u64) -> Option<u64> {
    Some(match op {
        0xdb => a & b,
        0xdf => !a & b,
        0xeb => a | b,
        0xef => a ^ b,
        0xd4 => a.wrapping_add(b),                                // PADDQ
        0xfb => a.wrapping_sub(b),                                // PSUBQ
        0xf4 => (a & LOW32) * (b & LOW32),                        // PMULUDQ
        0xf5 => {
            // PMADDWD: the products of the words, added in pairs.
            let mut r = 0;
            for i in 0..2 {
                let p0 = sxl(a >> (i * 32), 16) * sxl(b >> (i * 32), 16);
                let p1 = sxl(a >> (i * 32 + 16), 16) * sxl(b >> (i * 32 + 16), 16);
                r |= ((p0 + p1) as u64 & LOW32) << (i * 32);
            }
            r
        }
        0xf6 => {
            // PSADBW: the sum of the bytes' differences.
            (0..8).map(|i| (a >> (i * 8) & 0xff).abs_diff(b >> (i * 8) & 0xff)).sum()
        }
        _ => {
            let w = lane_w(op);
            if w == 0 {
                return None;
            }
            let m = (1u64 << w) - 1;
            let mut r = 0;
            for at in (0..64).step_by(w as usize) {
                r |= (lane(op, a >> at & m, b >> at & m, w) & m) << at;
            }
            r
        }
    })
}

/// A shift of every lane of a word by `n`: kind 0 right, 1 right keeping the sign, 2
/// left.
fn pshift(kind: u8, w: u32, a: u64, n: u64) -> u64 {
    if w == 64 {
        return match (n > 63, kind) {
            (true, _) => 0,
            (false, 2) => a << n,
            (false, _) => a >> n,
        };
    }
    let m = (1u64 << w) - 1;
    let mut r = 0;
    for at in (0..64).step_by(w as usize) {
        let x = a >> at & m;
        let v = if kind == 1 {
            (sxl(x, w) >> n.min(w as u64 - 1)) as u64
        } else if n >= w as u64 {
            0
        } else if kind == 2 {
            x << n
        } else {
            x >> n
        };
        r |= (v & m) << at;
    }
    r
}

/// The lanes of `x` and `y`, `e` bits each, taken in turn: x0 y0 x1 y1 ... The first 64
/// bits and the rest.
fn weave(x: u64, y: u64, e: u32) -> (u64, u64) {
    let m = if e == 32 { LOW32 } else { (1u64 << e) - 1 };
    let (mut lo, mut hi) = (0, 0);
    for i in 0..64 / e {
        let (a, b) = (x >> (i * e) & m, y >> (i * e) & m);
        let at = i * 2 * e;
        if at < 64 {
            lo |= a << at | b << (at + e);
        } else {
            hi |= a << (at - 64) | b << (at - 64 + e);
        }
    }
    (lo, hi)
}

/// The lanes of `x`, `w` bits each, each squeezed into half as many bits: by its sign,
/// or (to an unsigned one) from zero up.
fn pack(x: u64, w: u32, unsigned: bool) -> u64 {
    let h = w / 2;
    let top = 1i64 << (h - 1);
    let mut r = 0;
    for i in 0..64 / w {
        let v = sxl(x >> (i * w), w);
        let v = if unsigned { v.clamp(0, top * 2 - 1) } else { v.clamp(-top, top - 1) };
        r |= (v as u64 & ((1 << h) - 1)) << (i * h);
    }
    r
}

/// The two-operand packed integer instructions on the words of the destination (`a`)
/// and of the source (`b`); `None` for an opcode that is none.
fn pint(op: u8, a: [u64; 2], b: [u64; 2]) -> Option<[u64; 2]> {
    // Shifts by the count in the source's low word.
    let by_count = match op {
        0xd1 => Some((0, 16)),
        0xd2 => Some((0, 32)),
        0xd3 => Some((0, 64)),
        0xe1 => Some((1, 16)),
        0xe2 => Some((1, 32)),
        0xf1 => Some((2, 16)),
        0xf2 => Some((2, 32)),
        0xf3 => Some((2, 64)),
        _ => None,
    };
    if let Some((kind, w)) = by_count {
        return Some([pshift(kind, w, a[0], b[0]), pshift(kind, w, a[1], b[0])]);
    }
    let lane_of = |op: u8, first: u8| 8 << (op - first);
    Some(match op {
        0x60..=0x62 => weave(a[0], b[0], lane_of(op, 0x60)).into(),
        0x68..=0x6a => weave(a[1], b[1], lane_of(op, 0x68)).into(),
        0x6c => [a[0], b[0]],                                     // PUNPCKLQDQ
        0x6d => [a[1], b[1]],                                     // PUNPCKHQDQ
        0x63 | 0x67 | 0x6b => {
            let pw = if op == 0x6b { 32 } else { 16 };
            let un = op == 0x67;
            [pack(a[0], pw, un) | pack(a[1], pw, un) << 32, pack(b[0], pw, un) | pack(b[1], pw, un) << 32]
        }
        _ => [pop64(op, a[0], b[0])?, pop64(op, a[1], b[1])?],
    })
}

/// The lanes of 32 bits picked by two bits of `imm` each: the low two from `x`, the
/// high two from `y` (SHUFPS; PSHUFD with `x` and `y` the same).
fn pick4(x: [u64; 2], y: [u64; 2], imm: u64) -> [u64; 2] {
    let (mut lo, mut hi) = (0, 0);
    for i in 0..2 {
        let k = (imm >> (i * 2) & 3) as usize;
        lo |= (x[k / 2] >> ((k & 1) * 32) & LOW32) << (i * 32);
        let j = (imm >> (i * 2 + 4) & 3) as usize;
        hi |= (y[j / 2] >> ((j & 1) * 32) & LOW32) << (i * 32);
    }
    [lo, hi]
}

/// A shuffle of four lanes of 16 bits inside a word, by two bits of `imm` to a lane.
fn shuf4(x: u64, imm: u64) -> u64 {
    (0..4).map(|i| (x >> ((imm >> (i * 2) & 3) * 16) & 0xffff) << (i * 16)).fold(0, |r, v| r | v)
}

// ---- Floats -----------------------------------------------------------------------------

fn fs(q: u64) -> f32 {
    f32::from_bits(q as u32)
}

fn fd(q: u64) -> f64 {
    f64::from_bits(q)
}

fn nan32(x: u64) -> bool {
    x & 0x7f80_0000 == 0x7f80_0000 && x & 0x007f_ffff != 0
}

fn nan64(x: u64) -> bool {
    x & 0x7ff0_0000_0000_0000 == 0x7ff0_0000_0000_0000 && x & 0x000f_ffff_ffff_ffff != 0
}

/// Add, subtract, multiply, divide, the square root, and the two reciprocals, which
/// are exact here where the chip's are approximate.
macro_rules! fop {
    ($op:expr, $a:expr, $b:expr) => {
        match $op {
            0x58 => $a + $b,
            0x59 => $a * $b,
            0x5c => $a - $b,
            0x5e => $a / $b,
            _ => $b.sqrt(),
        }
    };
}

/// The arithmetic of one opcode on the bits of two singles (the low halves of `a` and
/// `b`), with what the chip does where a number is missing:
/// - the smaller and the larger give the second operand when either is not a number,
///   and when the two are equal (so for zeros of both signs);
/// - an operand that is not a number comes out, the first before the second, made
///   quiet;
/// - a result that is not a number, of operands that were, is the one "real
///   indefinite": quiet, with the sign set.
fn far32(op: u8, a: u64, b: u64) -> u64 {
    let (a, b) = (a & LOW32, b & LOW32);
    // RSQRTSS and RCPSS are not arithmetic: the CPU's own tables (R103).
    match op {
        0x52 => return super::approx::rsqrt(b as u32) as u64,
        0x53 => return super::approx::rcp(b as u32) as u64,
        _ => {}
    }
    if op == 0x5d || op == 0x5f {
        if nan32(a) || nan32(b) {
            return b;
        }
        let (x, y) = (fs(a), fs(b));
        return if (op == 0x5d && x < y) || (op == 0x5f && x > y) { a } else { b };
    }
    let unary = op == 0x51;
    if !unary && nan32(a) {
        return a | 0x0040_0000;
    }
    if nan32(b) {
        return b | 0x0040_0000;
    }
    let (x, y) = (fs(a), fs(b));
    let r: f32 = fop!(op, x, y);
    if r.is_nan() { 0xffc0_0000 } else { r.to_bits() as u64 }
}

/// The same for two doubles.
fn far64(op: u8, a: u64, b: u64) -> u64 {
    if op == 0x5d || op == 0x5f {
        if nan64(a) || nan64(b) {
            return b;
        }
        let (x, y) = (fd(a), fd(b));
        return if (op == 0x5d && x < y) || (op == 0x5f && x > y) { a } else { b };
    }
    if op != 0x51 && nan64(a) {
        return a | 0x0008_0000_0000_0000;
    }
    if nan64(b) {
        return b | 0x0008_0000_0000_0000;
    }
    let (x, y) = (fd(a), fd(b));
    let r: f64 = fop!(op, x, y);
    if r.is_nan() { 0xfff8_0000_0000_0000 } else { r.to_bits() }
}

/// A comparison by predicate 0 to 7: equal, less, less or equal, unordered, and their
/// opposites.
fn fcmp(pred: u64, a: f64, b: f64) -> bool {
    let un = a.is_nan() || b.is_nan();
    match pred & 7 {
        0 => !un && a == b,
        1 => !un && a < b,
        2 => !un && a <= b,
        3 => un,
        4 => un || a != b,
        5 => un || a >= b,
        6 => un || a > b,
        _ => !un,
    }
}

/// A double's bits as a single's. What is not a number keeps its sign and the top of
/// what it carries, and is made quiet.
fn cvt_ds(q: u64) -> u64 {
    if nan64(q) {
        return (q >> 63) << 31 | 0x7fc0_0000 | q >> 29 & 0x003f_ffff;
    }
    (fd(q) as f32).to_bits() as u64
}

/// A single's bits as a double's, in the same way.
fn cvt_sd(q: u64) -> u64 {
    let q = q & LOW32;
    if nan32(q) {
        return (q >> 31) << 63 | 0x7ff8_0000_0000_0000 | (q & 0x003f_ffff) << 29;
    }
    (fs(q) as f64).to_bits()
}

/// A 32-bit integer in the low half of `v` as a single's bits, and as a double's.
fn i32_single(v: u64) -> u64 {
    (v as i32 as f32).to_bits() as u64
}

fn i32_double(v: u64) -> u64 {
    (v as i32 as f64).to_bits()
}

impl Run<'_> {
    /// A float as a whole number: cut off, or rounded as MXCSR says (to nearest, down,
    /// up, or toward zero).
    fn round_rc(&self, v: f64, cut: bool) -> f64 {
        if cut {
            return v.trunc();
        }
        match self.c.mxcsr >> 13 & 3 {
            0 => v.round_ties_even(),
            1 => v.floor(),
            2 => v.ceil(),
            _ => v.trunc(),
        }
    }

    /// As a 32-bit integer; out of range, or not a number, the "integer indefinite".
    fn to_i32(&self, v: f64, cut: bool) -> u64 {
        let x = self.round_rc(v, cut);
        if x.is_nan() || !(-2147483648.0..2147483648.0).contains(&x) {
            return 0x8000_0000;
        }
        x as i64 as u64 & LOW32
    }

    fn to_i64(&self, v: f64, cut: bool) -> u64 {
        let x = self.round_rc(v, cut);
        if x.is_nan() || !(-9223372036854775808.0..9223372036854775808.0).contains(&x) {
            return 0x8000_0000_0000_0000;
        }
        x as i64 as u64
    }

    /// The flags of a comparison of two singles or two doubles: ZF, PF and CF, the rest
    /// of the six clear.
    fn comis(&mut self, x: f64, y: f64) {
        self.c.rflags &= !ARITH;
        if x.is_nan() || y.is_nan() {
            self.c.rflags |= ZF | PF | CF;
        } else if x < y {
            self.c.rflags |= CF;
        } else if x == y {
            self.c.rflags |= ZF;
        }
    }

    /// FXSAVE: the x87's and SSE's state in 512 bytes of memory, which is how a kernel
    /// keeps it for a program that is not running. The control and status words, a bit
    /// for each x87 register in use, MXCSR and the bits of it that exist, the eight x87
    /// registers as 80-bit values in sixteen bytes each, and the sixteen XMM registers.
    /// The last x87 instruction's address and operand are not kept, and are written as
    /// zero. The bytes after the XMM registers are left as they were.
    fn fxsave(&mut self) -> R<()> {
        let image = fx_image(self.c);
        Ok(self.m.write_bytes(self.ea, &image)?)
    }

    /// FXRSTOR. An MXCSR with a bit that does not exist is refused.
    fn fxrstor(&mut self) -> R<()> {
        let mut b = [0u8; 416];
        self.m.read_bytes(self.ea, &mut b)?;
        if fx_take(self.c, &b) { Ok(()) } else { Err(Stop::Protection) }
    }

    /// 0F AE: FXSAVE, FXRSTOR, LDMXCSR and STMXCSR by the reg field with a memory
    /// operand; the fences with a register one, and CLFLUSH, which have nothing to do
    /// here.
    fn group15(&mut self, _: &Form) -> R<()> {
        self.modrm(0)?;
        let field = self.reg & 7;
        if self.md == 3 {
            return if field < 5 { Err(self.not_written()) } else { Ok(()) };
        }
        match field {
            0 => self.fxsave()?,
            1 => self.fxrstor()?,
            2 => self.c.mxcsr = self.rd(self.ea, 32)? as u32 & 0xffff,
            3 => self.wr(self.ea, 32, self.c.mxcsr as u64)?,
            7 => {}
            _ => return Err(self.not_written()),
        }
        Ok(())
    }
}

// ---- The table ------------------------------------------------------------------------

/// An instruction of this file's as decoded: what the legacy encoding and VEX both
/// come to (ADR 0022, point 3). The legacy prefixes fill it today; the VEX prefix
/// will fill the same fields.
pub(super) struct Form {
    /// The mandatory prefix: 0 none, 1 66h, 2 F3h, 3 F2h.
    pp: u8,
    op: u8,
    /// How many lanes of 128 bits the vector has: 1, or 2 for VEX.256.
    lanes: usize,
    /// REX.W, or VEX.W: a general register's operand is 64 bits wide.
    w: bool,
    /// The first source register where the encoding names one apart from the
    /// destination (VEX.vvvv). The legacy encoding names none: the destination is
    /// the first source. With it, the bits above the vector are zeroed.
    v: Option<usize>,
}

/// What follows the opcode.
#[derive(Clone, Copy, PartialEq, Eq)]
enum After {
    /// ModRM and what it asks for.
    Modrm,
    /// The same and then a byte.
    ModrmByte,
    /// Read by the instruction's own function.
    Own,
}

/// A row's operands, as its instruction's manual line has them: the destination
/// first. What the generator of cases reads (`tests/vectors/gen.rs`) to know how an
/// instruction is to be tried.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Ops {
    /// An XMM register; an XMM register or 128 bits of memory.
    VW,
    /// The same, the second 32 or 64 bits where it is memory.
    VWs,
    VWd,
    /// An XMM register; 64 bits of memory, never a register.
    VMd,
    /// An XMM register or memory (128, 32, 64 bits); an XMM register: a store.
    WV,
    WVs,
    WVd,
    /// Memory only (128, 64 bits); an XMM register.
    MV,
    MVd,
    /// An XMM register; a general register or memory, 32 bits or 64 with REX.W.
    VE,
    /// A general register or memory, 32 or 64 bits; an XMM register.
    EV,
    /// A general register, 32 or 64 bits; an XMM register or memory of 32 or 64 bits.
    GWs,
    GWd,
    /// A general register; an XMM register, never memory.
    GU,
    /// An XMM register; another, never memory (MASKMOVDQU, which stores at RDI).
    VU,
    /// Memory of 32 or 64 bits; a general register (MOVNTI).
    MG,
    /// An XMM register named by r/m, with the opcode's kind in ModRM's middle
    /// field (the shifts by a constant).
    U,
    /// An XMM register; a general register or 16 bits of memory (PINSRW).
    VEw,
    /// Not of one form: read by the instruction's own function (group 15).
    Own,
}

/// An encoding a row has. (VEX.128 and VEX.256 are the next two bits, when the VEX
/// prefix is read.)
const LEGACY: u8 = 1;

type Do = for<'a, 'b, 'c> fn(&'a mut Run<'b>, &'c Form) -> R<()>;

/// One instruction: in which map, behind which prefix, at which opcode; in which
/// encodings; what follows the opcode; and what does it. A row is an instruction
/// that exists: a prefix that selects nothing has no row.
pub(super) struct Row {
    pp: u8,
    op: u8,
    enc: u8,
    pub(super) ops: Ops,
    after: After,
    /// (Read by the tests so far: the rows are the list of what is to be tested.)
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) name: &'static str,
    run: Do,
}

const fn row(pp: u8, op: u8, name: &'static str, ops: Ops, run: Do) -> Row {
    Row { pp, op, enc: LEGACY, ops, after: After::Modrm, name, run }
}

const fn byte(pp: u8, op: u8, name: &'static str, ops: Ops, run: Do) -> Row {
    Row { pp, op, enc: LEGACY, ops, after: After::ModrmByte, name, run }
}

const fn own(pp: u8, op: u8, name: &'static str, run: Do) -> Row {
    Row { pp, op, enc: LEGACY, ops: Ops::Own, after: After::Own, name, run }
}

/// The map behind 0Fh.
#[rustfmt::skip]
pub(super) static MAP_0F: &[Row] = &[
    row(0, 0x10, "movups", Ops::VW, |r, f| r.mov_in(f)), row(1, 0x10, "movupd", Ops::VW, |r, f| r.mov_in(f)),
    row(2, 0x10, "movss", Ops::VWs, |r, f| r.mov_in(f)), row(3, 0x10, "movsd", Ops::VWd, |r, f| r.mov_in(f)),
    row(0, 0x11, "movups", Ops::WV, |r, f| r.mov_out(f)), row(1, 0x11, "movupd", Ops::WV, |r, f| r.mov_out(f)),
    row(2, 0x11, "movss", Ops::WVs, |r, f| r.mov_out(f)), row(3, 0x11, "movsd", Ops::WVd, |r, f| r.mov_out(f)),
    row(0, 0x12, "movlps, movhlps", Ops::VWd, |r, f| r.movl_in(f)), row(1, 0x12, "movlpd", Ops::VMd, |r, f| r.movl_in(f)),
    row(0, 0x13, "movlps", Ops::MVd, |r, f| r.movl_out(f)), row(1, 0x13, "movlpd", Ops::MVd, |r, f| r.movl_out(f)),
    row(0, 0x14, "unpcklps", Ops::VW, |r, f| r.unpck(f)), row(1, 0x14, "unpcklpd", Ops::VW, |r, f| r.unpck(f)),
    row(0, 0x15, "unpckhps", Ops::VW, |r, f| r.unpck(f)), row(1, 0x15, "unpckhpd", Ops::VW, |r, f| r.unpck(f)),
    row(0, 0x16, "movhps, movlhps", Ops::VWd, |r, f| r.movh_in(f)), row(1, 0x16, "movhpd", Ops::VMd, |r, f| r.movh_in(f)),
    row(0, 0x17, "movhps", Ops::MVd, |r, f| r.movh_out(f)), row(1, 0x17, "movhpd", Ops::MVd, |r, f| r.movh_out(f)),
    row(0, 0x28, "movaps", Ops::VW, |r, f| r.mov_whole_in(f)), row(1, 0x28, "movapd", Ops::VW, |r, f| r.mov_whole_in(f)),
    row(0, 0x29, "movaps", Ops::WV, |r, f| r.mov_whole_out(f)), row(1, 0x29, "movapd", Ops::WV, |r, f| r.mov_whole_out(f)),
    row(2, 0x2a, "cvtsi2ss", Ops::VE, |r, f| r.cvtsi2(f)), row(3, 0x2a, "cvtsi2sd", Ops::VE, |r, f| r.cvtsi2(f)),
    row(0, 0x2b, "movntps", Ops::MV, |r, f| r.mov_past_cache(f)), row(1, 0x2b, "movntpd", Ops::MV, |r, f| r.mov_past_cache(f)),
    row(2, 0x2c, "cvttss2si", Ops::GWs, |r, f| r.cvt2si(f)), row(3, 0x2c, "cvttsd2si", Ops::GWd, |r, f| r.cvt2si(f)),
    row(2, 0x2d, "cvtss2si", Ops::GWs, |r, f| r.cvt2si(f)), row(3, 0x2d, "cvtsd2si", Ops::GWd, |r, f| r.cvt2si(f)),
    row(0, 0x2e, "ucomiss", Ops::VWs, |r, f| r.comi(f)), row(1, 0x2e, "ucomisd", Ops::VWd, |r, f| r.comi(f)),
    row(0, 0x2f, "comiss", Ops::VWs, |r, f| r.comi(f)), row(1, 0x2f, "comisd", Ops::VWd, |r, f| r.comi(f)),
    row(0, 0x50, "movmskps", Ops::GU, |r, f| r.movmsk(f)), row(1, 0x50, "movmskpd", Ops::GU, |r, f| r.movmsk(f)),
    row(0, 0x51, "sqrtps", Ops::VW, |r, f| r.arith(f)), row(1, 0x51, "sqrtpd", Ops::VW, |r, f| r.arith(f)),
    row(2, 0x51, "sqrtss", Ops::VWs, |r, f| r.arith(f)), row(3, 0x51, "sqrtsd", Ops::VWd, |r, f| r.arith(f)),
    row(0, 0x52, "rsqrtps", Ops::VW, |r, f| r.arith(f)), row(2, 0x52, "rsqrtss", Ops::VWs, |r, f| r.arith(f)),
    row(0, 0x53, "rcpps", Ops::VW, |r, f| r.arith(f)), row(2, 0x53, "rcpss", Ops::VWs, |r, f| r.arith(f)),
    row(0, 0x54, "andps", Ops::VW, |r, f| r.logic(f)), row(1, 0x54, "andpd", Ops::VW, |r, f| r.logic(f)),
    row(0, 0x55, "andnps", Ops::VW, |r, f| r.logic(f)), row(1, 0x55, "andnpd", Ops::VW, |r, f| r.logic(f)),
    row(0, 0x56, "orps", Ops::VW, |r, f| r.logic(f)), row(1, 0x56, "orpd", Ops::VW, |r, f| r.logic(f)),
    row(0, 0x57, "xorps", Ops::VW, |r, f| r.logic(f)), row(1, 0x57, "xorpd", Ops::VW, |r, f| r.logic(f)),
    row(0, 0x58, "addps", Ops::VW, |r, f| r.arith(f)), row(1, 0x58, "addpd", Ops::VW, |r, f| r.arith(f)),
    row(2, 0x58, "addss", Ops::VWs, |r, f| r.arith(f)), row(3, 0x58, "addsd", Ops::VWd, |r, f| r.arith(f)),
    row(0, 0x59, "mulps", Ops::VW, |r, f| r.arith(f)), row(1, 0x59, "mulpd", Ops::VW, |r, f| r.arith(f)),
    row(2, 0x59, "mulss", Ops::VWs, |r, f| r.arith(f)), row(3, 0x59, "mulsd", Ops::VWd, |r, f| r.arith(f)),
    row(0, 0x5a, "cvtps2pd", Ops::VWd, |r, f| r.cvt_floats(f)), row(1, 0x5a, "cvtpd2ps", Ops::VW, |r, f| r.cvt_floats(f)),
    row(2, 0x5a, "cvtss2sd", Ops::VWs, |r, f| r.cvt_floats(f)), row(3, 0x5a, "cvtsd2ss", Ops::VWd, |r, f| r.cvt_floats(f)),
    row(0, 0x5b, "cvtdq2ps", Ops::VW, |r, f| r.cvt_dq_ps(f)), row(1, 0x5b, "cvtps2dq", Ops::VW, |r, f| r.cvt_dq_ps(f)),
    row(2, 0x5b, "cvttps2dq", Ops::VW, |r, f| r.cvt_dq_ps(f)),
    row(0, 0x5c, "subps", Ops::VW, |r, f| r.arith(f)), row(1, 0x5c, "subpd", Ops::VW, |r, f| r.arith(f)),
    row(2, 0x5c, "subss", Ops::VWs, |r, f| r.arith(f)), row(3, 0x5c, "subsd", Ops::VWd, |r, f| r.arith(f)),
    row(0, 0x5d, "minps", Ops::VW, |r, f| r.arith(f)), row(1, 0x5d, "minpd", Ops::VW, |r, f| r.arith(f)),
    row(2, 0x5d, "minss", Ops::VWs, |r, f| r.arith(f)), row(3, 0x5d, "minsd", Ops::VWd, |r, f| r.arith(f)),
    row(0, 0x5e, "divps", Ops::VW, |r, f| r.arith(f)), row(1, 0x5e, "divpd", Ops::VW, |r, f| r.arith(f)),
    row(2, 0x5e, "divss", Ops::VWs, |r, f| r.arith(f)), row(3, 0x5e, "divsd", Ops::VWd, |r, f| r.arith(f)),
    row(0, 0x5f, "maxps", Ops::VW, |r, f| r.arith(f)), row(1, 0x5f, "maxpd", Ops::VW, |r, f| r.arith(f)),
    row(2, 0x5f, "maxss", Ops::VWs, |r, f| r.arith(f)), row(3, 0x5f, "maxsd", Ops::VWd, |r, f| r.arith(f)),
    row(1, 0x60, "punpcklbw", Ops::VW, |r, f| r.packed(f)), row(1, 0x61, "punpcklwd", Ops::VW, |r, f| r.packed(f)),
    row(1, 0x62, "punpckldq", Ops::VW, |r, f| r.packed(f)), row(1, 0x63, "packsswb", Ops::VW, |r, f| r.packed(f)),
    row(1, 0x64, "pcmpgtb", Ops::VW, |r, f| r.packed(f)), row(1, 0x65, "pcmpgtw", Ops::VW, |r, f| r.packed(f)),
    row(1, 0x66, "pcmpgtd", Ops::VW, |r, f| r.packed(f)), row(1, 0x67, "packuswb", Ops::VW, |r, f| r.packed(f)),
    row(1, 0x68, "punpckhbw", Ops::VW, |r, f| r.packed(f)), row(1, 0x69, "punpckhwd", Ops::VW, |r, f| r.packed(f)),
    row(1, 0x6a, "punpckhdq", Ops::VW, |r, f| r.packed(f)), row(1, 0x6b, "packssdw", Ops::VW, |r, f| r.packed(f)),
    row(1, 0x6c, "punpcklqdq", Ops::VW, |r, f| r.packed(f)), row(1, 0x6d, "punpckhqdq", Ops::VW, |r, f| r.packed(f)),
    row(1, 0x6e, "movd, movq", Ops::VE, |r, f| r.mov_from_general(f)),
    row(1, 0x6f, "movdqa", Ops::VW, |r, f| r.mov_whole_in(f)), row(2, 0x6f, "movdqu", Ops::VW, |r, f| r.mov_whole_in(f)),
    byte(1, 0x70, "pshufd", Ops::VW, |r, f| r.pshuf(f)), byte(2, 0x70, "pshufhw", Ops::VW, |r, f| r.pshuf(f)),
    byte(3, 0x70, "pshuflw", Ops::VW, |r, f| r.pshuf(f)),
    byte(1, 0x71, "psrlw, psraw, psllw by a constant", Ops::U, |r, f| r.shift_by_constant(f)),
    byte(1, 0x72, "psrld, psrad, pslld by a constant", Ops::U, |r, f| r.shift_by_constant(f)),
    byte(1, 0x73, "psrlq, psrldq, psllq, pslldq by a constant", Ops::U, |r, f| r.shift_by_constant(f)),
    row(1, 0x74, "pcmpeqb", Ops::VW, |r, f| r.packed(f)), row(1, 0x75, "pcmpeqw", Ops::VW, |r, f| r.packed(f)),
    row(1, 0x76, "pcmpeqd", Ops::VW, |r, f| r.packed(f)),
    row(1, 0x7e, "movd, movq", Ops::EV, |r, f| r.mov_to_general(f)), row(2, 0x7e, "movq", Ops::VWd, |r, f| r.movq_in(f)),
    row(1, 0x7f, "movdqa", Ops::WV, |r, f| r.mov_whole_out(f)), row(2, 0x7f, "movdqu", Ops::WV, |r, f| r.mov_whole_out(f)),
    own(0, 0xae, "fxsave, fxrstor, ldmxcsr, stmxcsr, the fences, clflush", |r, f| r.group15(f)),
    own(1, 0xae, "clflush behind 66h", |r, f| r.group15(f)),
    own(2, 0xae, "group 15 behind F3h", |r, f| r.group15(f)),
    own(3, 0xae, "group 15 behind F2h", |r, f| r.group15(f)),
    byte(0, 0xc2, "cmpps", Ops::VW, |r, f| r.cmp(f)), byte(1, 0xc2, "cmppd", Ops::VW, |r, f| r.cmp(f)),
    byte(2, 0xc2, "cmpss", Ops::VWs, |r, f| r.cmp(f)), byte(3, 0xc2, "cmpsd", Ops::VWd, |r, f| r.cmp(f)),
    row(0, 0xc3, "movnti", Ops::MG, |r, f| r.movnti(f)),
    byte(1, 0xc4, "pinsrw", Ops::VEw, |r, f| r.pinsrw(f)), byte(1, 0xc5, "pextrw", Ops::GU, |r, f| r.pextrw(f)),
    byte(0, 0xc6, "shufps", Ops::VW, |r, f| r.shuf(f)), byte(1, 0xc6, "shufpd", Ops::VW, |r, f| r.shuf(f)),
    row(1, 0xd1, "psrlw", Ops::VW, |r, f| r.packed(f)), row(1, 0xd2, "psrld", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xd3, "psrlq", Ops::VW, |r, f| r.packed(f)), row(1, 0xd4, "paddq", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xd5, "pmullw", Ops::VW, |r, f| r.packed(f)), row(1, 0xd6, "movq", Ops::WVd, |r, f| r.movq_out(f)),
    row(1, 0xd7, "pmovmskb", Ops::GU, |r, f| r.pmovmskb(f)), row(1, 0xd8, "psubusb", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xd9, "psubusw", Ops::VW, |r, f| r.packed(f)), row(1, 0xda, "pminub", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xdb, "pand", Ops::VW, |r, f| r.packed(f)), row(1, 0xdc, "paddusb", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xdd, "paddusw", Ops::VW, |r, f| r.packed(f)), row(1, 0xde, "pmaxub", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xdf, "pandn", Ops::VW, |r, f| r.packed(f)), row(1, 0xe0, "pavgb", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xe1, "psraw", Ops::VW, |r, f| r.packed(f)), row(1, 0xe2, "psrad", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xe3, "pavgw", Ops::VW, |r, f| r.packed(f)), row(1, 0xe4, "pmulhuw", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xe5, "pmulhw", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xe6, "cvttpd2dq", Ops::VW, |r, f| r.cvt_dq_pd(f)), row(2, 0xe6, "cvtdq2pd", Ops::VWd, |r, f| r.cvt_dq_pd(f)),
    row(3, 0xe6, "cvtpd2dq", Ops::VW, |r, f| r.cvt_dq_pd(f)),
    row(1, 0xe7, "movntdq", Ops::MV, |r, f| r.mov_past_cache(f)), row(1, 0xe8, "psubsb", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xe9, "psubsw", Ops::VW, |r, f| r.packed(f)), row(1, 0xea, "pminsw", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xeb, "por", Ops::VW, |r, f| r.packed(f)), row(1, 0xec, "paddsb", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xed, "paddsw", Ops::VW, |r, f| r.packed(f)), row(1, 0xee, "pmaxsw", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xef, "pxor", Ops::VW, |r, f| r.packed(f)), row(1, 0xf1, "psllw", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xf2, "pslld", Ops::VW, |r, f| r.packed(f)), row(1, 0xf3, "psllq", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xf4, "pmuludq", Ops::VW, |r, f| r.packed(f)), row(1, 0xf5, "pmaddwd", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xf6, "psadbw", Ops::VW, |r, f| r.packed(f)), row(1, 0xf7, "maskmovdqu", Ops::VU, |r, f| r.maskmov(f)),
    row(1, 0xf8, "psubb", Ops::VW, |r, f| r.packed(f)), row(1, 0xf9, "psubw", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xfa, "psubd", Ops::VW, |r, f| r.packed(f)), row(1, 0xfb, "psubq", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xfc, "paddb", Ops::VW, |r, f| r.packed(f)), row(1, 0xfd, "paddw", Ops::VW, |r, f| r.packed(f)),
    row(1, 0xfe, "paddd", Ops::VW, |r, f| r.packed(f)),
];

/// The rows, a line each, for `r64m --rows`: the map, the prefix, the opcode, the
/// operands, whether a byte follows, and the name.
pub fn rows() -> String {
    let mut text = String::new();
    for (map, rows) in MAPS {
        for row in rows {
            text += &format!("{map} {} {:02x} {:?} {} {}\n", row.pp, row.op, row.ops, (row.after == After::ModrmByte) as u8, row.name);
        }
    }
    text
}

/// Where each (prefix, opcode) is in a map's rows, one more than its place; 0 for
/// none. Made when r64m is built.
const fn index(rows: &[Row]) -> [u8; 1024] {
    let mut at = [0u8; 1024];
    let mut i = 0;
    while i < rows.len() {
        let key = (rows[i].pp as usize) << 8 | rows[i].op as usize;
        assert!(at[key] == 0, "two rows for one instruction");
        assert!(i < 255);
        at[key] = i as u8 + 1;
        i += 1;
    }
    at
}

/// The map behind 0F 38h. (Its instructions without a prefix are of MMX registers,
/// and not written: see the head of this file.)
#[rustfmt::skip]
pub(super) static MAP_0F38: &[Row] = &[
    row(1, 0x00, "pshufb", Ops::VW, |r, f| r.pshufb(f)),
    row(1, 0x01, "phaddw", Ops::VW, |r, f| r.across(f)), row(1, 0x02, "phaddd", Ops::VW, |r, f| r.across(f)),
    row(1, 0x03, "phaddsw", Ops::VW, |r, f| r.across(f)), row(1, 0x04, "pmaddubsw", Ops::VW, |r, f| r.pmaddubsw(f)),
    row(1, 0x05, "phsubw", Ops::VW, |r, f| r.across(f)), row(1, 0x06, "phsubd", Ops::VW, |r, f| r.across(f)),
    row(1, 0x07, "phsubsw", Ops::VW, |r, f| r.across(f)),
    row(1, 0x08, "psignb", Ops::VW, |r, f| r.psign(f)), row(1, 0x09, "psignw", Ops::VW, |r, f| r.psign(f)),
    row(1, 0x0a, "psignd", Ops::VW, |r, f| r.psign(f)), row(1, 0x0b, "pmulhrsw", Ops::VW, |r, f| r.pmulhrsw(f)),
    row(1, 0x1c, "pabsb", Ops::VW, |r, f| r.pabs(f)), row(1, 0x1d, "pabsw", Ops::VW, |r, f| r.pabs(f)),
    row(1, 0x1e, "pabsd", Ops::VW, |r, f| r.pabs(f)),
];

/// The map behind 0F 3Ah: every instruction of it has a byte after its operands.
#[rustfmt::skip]
pub(super) static MAP_0F3A: &[Row] = &[
    byte(1, 0x0f, "palignr", Ops::VW, |r, f| r.palignr(f)),
];

/// The maps, each with the bytes it is behind as `r64m --rows` writes them.
static MAPS: [(&str, &[Row]); 3] = [("0f", MAP_0F), ("0f38", MAP_0F38), ("0f3a", MAP_0F3A)];

static INDEX_0F: [u8; 1024] = index(MAP_0F);
static INDEX_0F38: [u8; 1024] = index(MAP_0F38);
static INDEX_0F3A: [u8; 1024] = index(MAP_0F3A);

/// The row of a map (0 behind 0Fh, 1 behind 0F 38h, 2 behind 0F 3Ah) for this prefix
/// and opcode, if there is one.
#[inline]
fn find(map: usize, pp: u8, op: u8) -> Option<&'static Row> {
    let (index, rows) = match map {
        0 => (&INDEX_0F, MAP_0F),
        1 => (&INDEX_0F38, MAP_0F38),
        _ => (&INDEX_0F3A, MAP_0F3A),
    };
    match index[(pp as usize) << 8 | op as usize] {
        0 => None,
        n => Some(&rows[n as usize - 1]),
    }
}

/// A lane as its sixteen bytes, and back.
fn bytes_of(x: Lane) -> [u8; 16] {
    ((x[1] as u128) << 64 | x[0] as u128).to_le_bytes()
}

fn lane_of(b: [u8; 16]) -> Lane {
    let x = u128::from_le_bytes(b);
    [x as u64, (x >> 64) as u64]
}

/// A lane's elements of `w` bits (8, 16 or 32), each with its sign, lowest first.
fn elements(x: Lane, w: u32) -> Vec<i64> {
    let whole = (x[1] as u128) << 64 | x[0] as u128;
    (0..128 / w).map(|i| sxl((whole >> (i * w)) as u64, w)).collect()
}

/// And a lane of such elements, each cut to its width.
fn lane_from(elements: &[i64], w: u32) -> Lane {
    let mask = (1u128 << w) - 1;
    let whole = elements.iter().enumerate().fold(0u128, |all, (i, &e)| all | (e as u128 & mask) << (i as u32 * w));
    [whole as u64, (whole >> 64) as u64]
}

/// One lane of 128 bits, low word first.
type Lane = [u64; 2];

impl Run<'_> {
    /// An instruction behind 0Fh that `is` this file's: its row found and run.
    pub(super) fn sse(&mut self, op: u8) -> R<()> {
        self.in_map(0, op)
    }

    /// An instruction behind 0F 38h (`second` 38h) or 0F 3Ah.
    pub(super) fn sse_behind(&mut self, second: u8, op: u8) -> R<()> {
        self.in_map(if second == 0x38 { 1 } else { 2 }, op)
    }

    fn in_map(&mut self, map: usize, op: u8) -> R<()> {
        // Which prefix chose the instruction: 0 none, 1 66h, 2 F3h, 3 F2h.
        let pp = match (self.rep, self.p66) {
            (0xf3, _) => 2,
            (0xf2, _) => 3,
            (_, true) => 1,
            _ => 0,
        };
        let Some(row) = find(map, pp, op).filter(|row| row.enc & LEGACY != 0) else {
            return Err(self.not_written());
        };
        let f = Form { pp, op, lanes: 1, w: self.rex & 8 != 0, v: None };
        match row.after {
            After::Modrm => self.modrm(0)?,
            After::ModrmByte => self.modrm(1)?,
            After::Own => {}
        }
        (row.run)(self, &f)
    }

    // ---- What every function reads and writes through ---------------------------------

    /// Lane `k` of register `i`. (There is one lane until there are YMM registers.)
    #[inline(always)]
    fn lane(&self, i: usize, k: usize) -> Lane {
        debug_assert!(k == 0);
        [self.c.xmm[i * 2], self.c.xmm[i * 2 + 1]]
    }

    /// The first source's lane `k`: the register VEX names, or the destination.
    #[inline(always)]
    fn first(&self, f: &Form, dst: usize, k: usize) -> Lane {
        self.lane(f.v.unwrap_or(dst), k)
    }

    /// Lane `k` of the register or of the memory that r/m names.
    #[inline(always)]
    fn second(&self, k: usize) -> R<Lane> {
        if self.md == 3 {
            return Ok(self.lane(self.rm, k));
        }
        let at = self.ea.wrapping_add(16 * k as u64);
        Ok([self.rd(at, 64)?, self.rd(at.wrapping_add(8), 64)?])
    }

    /// The low 64 bits of the register or of the memory that r/m names.
    #[inline(always)]
    fn second64(&self) -> R<u64> {
        if self.md == 3 { Ok(self.c.xmm[self.rm * 2]) } else { self.rd(self.ea, 64) }
    }

    /// Its low 32 bits.
    #[inline(always)]
    fn second32(&self) -> R<u64> {
        if self.md == 3 { Ok(self.c.xmm[self.rm * 2] & LOW32) } else { self.rd(self.ea, 32) }
    }

    /// Writes the vector's lanes to register `i`. The one place that knows what
    /// becomes of the bits above the vector: the legacy encoding leaves them, VEX
    /// zeroes them. (Nothing to do for either until there are YMM registers.)
    #[inline(always)]
    fn put(&mut self, f: &Form, i: usize, v: [Lane; 2]) {
        debug_assert!(f.lanes == 1);
        self.c.xmm[i * 2] = v[0][0];
        self.c.xmm[i * 2 + 1] = v[0][1];
    }

    /// Writes one lane, the vector being one lane whatever its length says: what a
    /// scalar instruction and a move of less than a register write.
    #[inline(always)]
    fn put128(&mut self, f: &Form, i: usize, v: Lane) {
        let one = Form { lanes: 1, ..*f };
        self.put(&one, i, [v, [0; 2]]);
    }

    /// The vector to the register or the memory that r/m names.
    fn store(&mut self, f: &Form, v: [Lane; 2]) -> R<()> {
        if self.md == 3 {
            self.put(f, self.rm, v);
            return Ok(());
        }
        for (k, lane) in v.iter().enumerate().take(f.lanes) {
            let at = self.ea.wrapping_add(16 * k as u64);
            self.wr(at, 64, lane[0])?;
            self.wr(at.wrapping_add(8), 64, lane[1])?;
        }
        Ok(())
    }

    /// The whole of register `i`, as long as the vector is.
    #[inline(always)]
    fn whole(&self, f: &Form, i: usize) -> [Lane; 2] {
        let mut v = [[0; 2]; 2];
        for (k, lane) in v.iter_mut().enumerate().take(f.lanes) {
            *lane = self.lane(i, k);
        }
        v
    }

    /// The whole of what r/m names.
    #[inline(always)]
    fn whole_second(&self, f: &Form) -> R<[Lane; 2]> {
        let mut v = [[0; 2]; 2];
        for (k, lane) in v.iter_mut().enumerate().take(f.lanes) {
            *lane = self.second(k)?;
        }
        Ok(v)
    }

    /// An instruction that is the same in every lane: the first source's and the
    /// second's lane give the destination's. Everything is read before anything is
    /// written.
    #[inline(always)]
    fn lanewise(&mut self, f: &Form, each: impl Fn(Lane, Lane) -> Lane) -> R<()> {
        let mut v = [[0; 2]; 2];
        for (k, lane) in v.iter_mut().enumerate().take(f.lanes) {
            *lane = each(self.first(f, self.reg, k), self.second(k)?);
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// A general register's width here.
    fn gw(f: &Form) -> u32 {
        if f.w { 64 } else { 32 }
    }

    // ---- The instructions -------------------------------------------------------------

    /// MOVUPS, MOVUPD, MOVSS, MOVSD to the register. From memory the scalar ones
    /// clear the rest of it; from a register they leave what the first source has.
    fn mov_in(&mut self, f: &Form) -> R<()> {
        if f.pp < 2 {
            let v = self.whole_second(f)?;
            self.put(f, self.reg, v);
        } else if self.md == 3 {
            let (a, s) = (self.first(f, self.reg, 0), self.lane(self.rm, 0));
            let keep = if f.pp == 2 { !LOW32 } else { 0 };
            self.put128(f, self.reg, [a[0] & keep | s[0] & !keep, a[1]]);
        } else {
            let low = self.rd(self.ea, if f.pp == 2 { 32 } else { 64 })?;
            self.put128(f, self.reg, [low, 0]);
        }
        Ok(())
    }

    /// And from it.
    fn mov_out(&mut self, f: &Form) -> R<()> {
        if f.pp < 2 {
            self.store(f, self.whole(f, self.reg))
        } else if self.md == 3 {
            let (a, s) = (self.first(f, self.rm, 0), self.lane(self.reg, 0));
            let keep = if f.pp == 2 { !LOW32 } else { 0 };
            self.put128(f, self.rm, [a[0] & keep | s[0] & !keep, a[1]]);
            Ok(())
        } else {
            self.wr(self.ea, if f.pp == 2 { 32 } else { 64 }, self.c.xmm[self.reg * 2])
        }
    }

    /// MOVLPS and MOVLPD from memory; between registers MOVHLPS, the source's high
    /// word.
    fn movl_in(&mut self, f: &Form) -> R<()> {
        let a = self.first(f, self.reg, 0);
        let low = if self.md == 3 { self.c.xmm[self.rm * 2 + 1] } else { self.rd(self.ea, 64)? };
        self.put128(f, self.reg, [low, a[1]]);
        Ok(())
    }

    fn movl_out(&mut self, _: &Form) -> R<()> {
        if self.md == 3 {
            return Err(self.not_written());
        }
        self.wr(self.ea, 64, self.c.xmm[self.reg * 2])
    }

    /// MOVHPS, MOVHPD, MOVLHPS.
    fn movh_in(&mut self, f: &Form) -> R<()> {
        let a = self.first(f, self.reg, 0);
        let high = self.second64()?;
        self.put128(f, self.reg, [a[0], high]);
        Ok(())
    }

    fn movh_out(&mut self, _: &Form) -> R<()> {
        if self.md == 3 {
            return Err(self.not_written());
        }
        self.wr(self.ea, 64, self.c.xmm[self.reg * 2 + 1])
    }

    /// UNPCKLPS, UNPCKLPD and the high ones.
    fn unpck(&mut self, f: &Form) -> R<()> {
        let (k, double) = ((f.op - 0x14) as usize, f.pp == 1);
        self.lanewise(f, |a, b| if double { [a[k], b[k]] } else { weave(a[k], b[k], 32).into() })
    }

    /// MOVAPS, MOVAPD, MOVDQA, MOVDQU to the register.
    fn mov_whole_in(&mut self, f: &Form) -> R<()> {
        let v = self.whole_second(f)?;
        self.put(f, self.reg, v);
        Ok(())
    }

    /// And from it.
    fn mov_whole_out(&mut self, f: &Form) -> R<()> {
        self.store(f, self.whole(f, self.reg))
    }

    /// MOVNTPS, MOVNTPD, MOVNTDQ: to memory only.
    fn mov_past_cache(&mut self, f: &Form) -> R<()> {
        if self.md == 3 {
            return Err(self.not_written());
        }
        self.store(f, self.whole(f, self.reg))
    }

    /// An integer in a general register or memory, 32 or 64 bits, to a float.
    fn cvtsi2(&mut self, f: &Form) -> R<()> {
        let v = self.rm_get(Self::gw(f))?;
        let wide = if f.w { v as i64 } else { v as i32 as i64 };
        let a = self.first(f, self.reg, 0);
        let low = if f.pp == 2 { a[0] & !LOW32 | (wide as f32).to_bits() as u64 } else { (wide as f64).to_bits() };
        self.put128(f, self.reg, [low, a[1]]);
        Ok(())
    }

    /// A float to an integer in a general register, cut off (2Ch) or rounded.
    fn cvt2si(&mut self, f: &Form) -> R<()> {
        let cut = f.op == 0x2c;
        let v = if f.pp == 2 { fs(self.second32()?) as f64 } else { fd(self.second64()?) };
        if f.w {
            self.c.reg[self.reg] = self.to_i64(v, cut);
        } else {
            self.sr(self.reg, 32, self.to_i32(v, cut));
        }
        Ok(())
    }

    /// UCOMISS, UCOMISD and COMISS, COMISD.
    fn comi(&mut self, f: &Form) -> R<()> {
        let x = self.c.xmm[self.reg * 2];
        if f.pp == 0 {
            self.comis(fs(x) as f64, fs(self.second32()?) as f64);
        } else {
            self.comis(fd(x), fd(self.second64()?));
        }
        Ok(())
    }

    /// MOVMSKPS, MOVMSKPD: the signs.
    fn movmsk(&mut self, f: &Form) -> R<()> {
        if self.md != 3 {
            return Err(self.not_written());
        }
        let [lo, hi] = self.lane(self.rm, 0);
        let signs = if f.pp == 1 {
            lo >> 63 | hi >> 63 << 1
        } else {
            lo >> 31 & 1 | lo >> 63 << 1 | (hi >> 31 & 1) << 2 | hi >> 63 << 3
        };
        self.sr(self.reg, 32, signs);
        Ok(())
    }

    /// The four forms of one arithmetic opcode: packed single, packed double, scalar
    /// single, scalar double.
    fn arith(&mut self, f: &Form) -> R<()> {
        let op = f.op;
        match f.pp {
            0 => self.lanewise(f, |a, b| {
                [far32(op, a[0], b[0]) | far32(op, a[0] >> 32, b[0] >> 32) << 32, far32(op, a[1], b[1]) | far32(op, a[1] >> 32, b[1] >> 32) << 32]
            }),
            1 => self.lanewise(f, |a, b| [far64(op, a[0], b[0]), far64(op, a[1], b[1])]),
            2 => {
                let (a, b) = (self.first(f, self.reg, 0), self.second32()?);
                self.put128(f, self.reg, [a[0] & !LOW32 | far32(op, a[0], b), a[1]]);
                Ok(())
            }
            _ => {
                let (a, b) = (self.first(f, self.reg, 0), self.second64()?);
                self.put128(f, self.reg, [far64(op, a[0], b), a[1]]);
                Ok(())
            }
        }
    }

    /// ANDPS, ANDNPS, ORPS, XORPS and the PD ones: the same bits.
    fn logic(&mut self, f: &Form) -> R<()> {
        let op = f.op;
        let word = move |x: u64, s: u64| match op {
            0x54 => x & s,
            0x55 => !x & s,
            0x56 => x | s,
            _ => x ^ s,
        };
        self.lanewise(f, |a, b| [word(a[0], b[0]), word(a[1], b[1])])
    }

    /// Between single and double.
    fn cvt_floats(&mut self, f: &Form) -> R<()> {
        let a = self.first(f, self.reg, 0);
        let v = match f.pp {
            0 => {
                let s = self.second64()?;
                [cvt_sd(s), cvt_sd(s >> 32)]
            }
            1 => {
                let [s0, s1] = self.second(0)?;
                [cvt_ds(s0) | cvt_ds(s1) << 32, 0]
            }
            2 => [cvt_sd(self.second32()?), a[1]],
            _ => [a[0] & !LOW32 | cvt_ds(self.second64()?), a[1]],
        };
        self.put128(f, self.reg, v);
        Ok(())
    }

    /// Four integers to singles, and back, rounded or cut off.
    fn cvt_dq_ps(&mut self, f: &Form) -> R<()> {
        let mut v = self.whole_second(f)?;
        for lane in v.iter_mut().take(f.lanes) {
            for word in lane.iter_mut() {
                let (lo, hi) = (*word & LOW32, *word >> 32);
                *word = if f.pp == 0 {
                    i32_single(lo) | i32_single(hi) << 32
                } else {
                    self.to_i32(fs(lo) as f64, f.pp == 2) | self.to_i32(fs(hi) as f64, f.pp == 2) << 32
                };
            }
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// MOVD and MOVQ from a general register or memory.
    fn mov_from_general(&mut self, f: &Form) -> R<()> {
        let low = self.rm_get(Self::gw(f))?;
        self.put128(f, self.reg, [low, 0]);
        Ok(())
    }

    /// MOVD and MOVQ to one.
    fn mov_to_general(&mut self, f: &Form) -> R<()> {
        self.rm_set(Self::gw(f), self.c.xmm[self.reg * 2])
    }

    /// MOVQ to an XMM register, from one or from memory.
    fn movq_in(&mut self, f: &Form) -> R<()> {
        let low = self.second64()?;
        self.put128(f, self.reg, [low, 0]);
        Ok(())
    }

    /// MOVQ from an XMM register.
    fn movq_out(&mut self, f: &Form) -> R<()> {
        let low = self.c.xmm[self.reg * 2];
        if self.md == 3 {
            self.put128(f, self.rm, [low, 0]);
            return Ok(());
        }
        self.wr(self.ea, 64, low)
    }

    /// MOVNTI.
    fn movnti(&mut self, f: &Form) -> R<()> {
        if self.md == 3 {
            return Err(self.not_written());
        }
        self.wr(self.ea, Self::gw(f), self.c.reg[self.reg])
    }

    /// Two integers to doubles, and two doubles to integers.
    fn cvt_dq_pd(&mut self, f: &Form) -> R<()> {
        let v = if f.pp == 2 {
            let s = self.second64()?;
            [i32_double(s), i32_double(s >> 32)]
        } else {
            let [s0, s1] = self.second(0)?;
            [self.to_i32(fd(s0), f.pp == 1) | self.to_i32(fd(s1), f.pp == 1) << 32, 0]
        };
        self.put128(f, self.reg, v);
        Ok(())
    }

    /// CMPPS and the others: all ones where the predicate holds.
    fn cmp(&mut self, f: &Form) -> R<()> {
        let single = |pred: u64, a: u64, b: u64| if fcmp(pred, fs(a) as f64, fs(b) as f64) { LOW32 } else { 0 };
        let double = |pred: u64, a: u64, b: u64| if fcmp(pred, fd(a), fd(b)) { !0 } else { 0 };
        match f.pp {
            2 => {
                let (x, y) = (self.first(f, self.reg, 0), self.second32()?);
                let pred = self.fb()?;
                self.put128(f, self.reg, [x[0] & !LOW32 | single(pred, x[0], y), x[1]]);
            }
            3 => {
                let (x, y) = (self.first(f, self.reg, 0), self.second64()?);
                let pred = self.fb()?;
                self.put128(f, self.reg, [double(pred, x[0], y), x[1]]);
            }
            pp => {
                let y = self.whole_second(f)?;
                let pred = self.fb()?;
                let mut v = [[0; 2]; 2];
                for k in 0..f.lanes {
                    let x = self.first(f, self.reg, k);
                    for w in 0..2 {
                        v[k][w] = if pp == 0 {
                            single(pred, x[w], y[k][w]) | single(pred, x[w] >> 32, y[k][w] >> 32) << 32
                        } else {
                            double(pred, x[w], y[k][w])
                        };
                    }
                }
                self.put(f, self.reg, v);
            }
        }
        Ok(())
    }

    /// SHUFPS: two lanes from the first source, two from the second. SHUFPD: one
    /// each.
    fn shuf(&mut self, f: &Form) -> R<()> {
        let y = self.whole_second(f)?;
        let imm = self.fb()?;
        let mut v = [[0; 2]; 2];
        for k in 0..f.lanes {
            let x = self.first(f, self.reg, k);
            v[k] = if f.pp == 1 { [x[(imm & 1) as usize], y[k][(imm >> 1 & 1) as usize]] } else { pick4(x, y[k], imm) };
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// PINSRW: a word from a general register or memory into a lane.
    fn pinsrw(&mut self, f: &Form) -> R<()> {
        let v = self.rm_get(16)?;
        let imm = self.fb()?;
        let at = (imm & 3) * 16;
        let mut x = self.first(f, self.reg, 0);
        let word = &mut x[(imm >> 2 & 1) as usize];
        *word = *word & !(0xffff << at) | v << at;
        self.put128(f, self.reg, x);
        Ok(())
    }

    /// PEXTRW: a lane into a general register.
    fn pextrw(&mut self, _: &Form) -> R<()> {
        if self.md != 3 {
            return Err(self.not_written());
        }
        let imm = self.fb()?;
        let x = self.c.xmm[self.rm * 2 + (imm >> 2 & 1) as usize];
        self.sr(self.reg, 32, x >> ((imm & 3) * 16) & 0xffff);
        Ok(())
    }

    /// PMOVMSKB: the bytes' top bits.
    fn pmovmskb(&mut self, _: &Form) -> R<()> {
        if self.md != 3 {
            return Err(self.not_written());
        }
        let [lo, hi] = self.lane(self.rm, 0);
        let mut bits = 0;
        for i in 0..8 {
            bits |= (lo >> (i * 8 + 7) & 1) << i | (hi >> (i * 8 + 7) & 1) << (i + 8);
        }
        self.sr(self.reg, 32, bits);
        Ok(())
    }

    /// MASKMOVDQU: the bytes of the register whose byte in the mask has its top bit
    /// set go to memory at RDI.
    fn maskmov(&mut self, _: &Form) -> R<()> {
        if self.md != 3 {
            return Err(self.not_written());
        }
        let am = if self.asz32 { LOW32 } else { !0 };
        let at = (self.c.reg[RDI] & am).wrapping_add(self.seg_base());
        let (bytes, mask) = (self.lane(self.reg, 0), self.lane(self.rm, 0));
        for i in 0..16u64 {
            let (k, sh) = ((i / 8) as usize, i % 8 * 8);
            if mask[k] >> (sh + 7) & 1 != 0 {
                self.wr(at.wrapping_add(i), 8, bytes[k] >> sh & 0xff)?;
            }
        }
        Ok(())
    }

    /// PSHUFD, PSHUFHW, PSHUFLW.
    fn pshuf(&mut self, f: &Form) -> R<()> {
        let mut v = self.whole_second(f)?;
        let imm = self.fb()?;
        for s in v.iter_mut().take(f.lanes) {
            *s = match f.pp {
                1 => pick4(*s, *s, imm),
                2 => [s[0], shuf4(s[1], imm)],
                _ => [shuf4(s[0], imm), s[1]],
            };
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// The shifts by a constant, of the register r/m names: /2 right, /4 right
    /// keeping the sign, /6 left; and of the whole register by bytes, /3 right and /7
    /// left. The result goes to the register VEX names, or back where it came from.
    fn shift_by_constant(&mut self, f: &Form) -> R<()> {
        if self.md != 3 {
            return Err(self.not_written());
        }
        let n = self.fb()?;
        let w = 16 << (f.op - 0x71);
        let field = self.reg & 7;
        let to = f.v.unwrap_or(self.rm);
        let mut v = self.whole(f, self.rm);
        let kind = match field {
            3 | 7 if f.op == 0x73 => 3,
            2 => 0,
            4 if f.op != 0x73 => 1,
            6 => 2,
            _ => return Err(Stop::Undefined),
        };
        for x in v.iter_mut().take(f.lanes) {
            if kind == 3 {
                let whole = (x[1] as u128) << 64 | x[0] as u128;
                let whole = match (n > 15, field) {
                    (true, _) => 0,
                    (false, 3) => whole >> (n * 8),
                    (false, _) => whole << (n * 8),
                };
                *x = [whole as u64, (whole >> 64) as u64];
            } else {
                *x = [pshift(kind, w, x[0], n), pshift(kind, w, x[1], n)];
            }
        }
        self.put(f, to, v);
        Ok(())
    }

    /// The packed integer instructions of two operands.
    fn packed(&mut self, f: &Form) -> R<()> {
        let op = f.op;
        // (Every row that names this function has an opcode `pint` knows.)
        self.lanewise(f, |a, b| pint(op, a, b).unwrap_or([0; 2]))
    }

    // ---- SSSE3 (R104) -----------------------------------------------------------------

    /// PSHUFB: each byte of the result is the first source's byte that the second's
    /// byte names by its low four bits, or zero where that byte's top bit is set.
    fn pshufb(&mut self, f: &Form) -> R<()> {
        self.lanewise(f, |a, b| {
            let (from, by) = (bytes_of(a), bytes_of(b));
            lane_of(std::array::from_fn(|i| if by[i] & 0x80 != 0 { 0 } else { from[(by[i] & 15) as usize] }))
        })
    }

    /// PHADDW, PHADDD, PHADDSW, PHSUBW, PHSUBD, PHSUBSW: neighbours added or
    /// subtracted (the lower less the higher), the first source's pairs into the
    /// result's low half and the second's into its high half; the two that end in
    /// SW kept within a word's range.
    fn across(&mut self, f: &Form) -> R<()> {
        let (w, sub, kept) = match f.op {
            0x01 => (16, false, false),
            0x02 => (32, false, false),
            0x03 => (16, false, true),
            0x05 => (16, true, false),
            0x06 => (32, true, false),
            _ => (16, true, true),
        };
        self.lanewise(f, |a, b| {
            let mut all = elements(a, w);
            all.extend(elements(b, w));
            let pairs: Vec<i64> = all
                .chunks(2)
                .map(|p| {
                    let r = if sub { p[0] - p[1] } else { p[0] + p[1] };
                    if kept { r.clamp(-0x8000, 0x7fff) } else { r }
                })
                .collect();
            lane_from(&pairs, w)
        })
    }

    /// PMADDUBSW: the first source's bytes, as they are, times the second's, with
    /// their signs; the products added in pairs and kept within a word's range.
    fn pmaddubsw(&mut self, f: &Form) -> R<()> {
        self.lanewise(f, |a, b| {
            let (x, y) = (bytes_of(a), bytes_of(b));
            let words: Vec<i64> = (0..8).map(|i| (x[2 * i] as i64 * y[2 * i] as i8 as i64 + x[2 * i + 1] as i64 * y[2 * i + 1] as i8 as i64).clamp(-0x8000, 0x7fff)).collect();
            lane_from(&words, 16)
        })
    }

    /// PSIGNB, PSIGNW, PSIGND: the first source's element, made negative where the
    /// second's is negative and zero where it is zero.
    fn psign(&mut self, f: &Form) -> R<()> {
        let w = 8 << (f.op - 0x08);
        self.lanewise(f, |a, b| {
            let signed: Vec<i64> = elements(a, w).into_iter().zip(elements(b, w)).map(|(x, y)| x * y.signum()).collect();
            lane_from(&signed, w)
        })
    }

    /// PMULHRSW: the words' product's bits 30 to 15, rounded by bit 14.
    fn pmulhrsw(&mut self, f: &Form) -> R<()> {
        self.lanewise(f, |a, b| {
            let words: Vec<i64> = elements(a, 16).into_iter().zip(elements(b, 16)).map(|(x, y)| ((x * y >> 14) + 1) >> 1).collect();
            lane_from(&words, 16)
        })
    }

    /// PABSB, PABSW, PABSD: the second source's elements without their signs. (The
    /// most negative stays as it is.)
    fn pabs(&mut self, f: &Form) -> R<()> {
        let w = 8 << (f.op - 0x1c);
        let mut v = self.whole_second(f)?;
        for lane in v.iter_mut().take(f.lanes) {
            let without: Vec<i64> = elements(*lane, w).into_iter().map(i64::abs).collect();
            *lane = lane_from(&without, w);
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// PALIGNR: the first source above the second, as one number of 32 bytes, moved
    /// right by the constant's count of bytes; its low sixteen.
    fn palignr(&mut self, f: &Form) -> R<()> {
        let b = self.whole_second(f)?;
        let count = self.fb()? as usize;
        let mut v = [[0; 2]; 2];
        for k in 0..f.lanes {
            let (high, low) = (bytes_of(self.first(f, self.reg, k)), bytes_of(b[k]));
            v[k] = lane_of(std::array::from_fn(|i| match i + count {
                at @ 0..16 => low[at],
                at @ 16..32 => high[at - 16],
                _ => 0,
            }));
        }
        self.put(f, self.reg, v);
        Ok(())
    }
}

/// The first 416 bytes of what FXSAVE writes, from the CPU's state.
pub(super) fn fx_image(c: &super::Cpu) -> [u8; 416] {
    let (cw, sw, used, st) = c.x87.fx_get();
    let mut b = [0u8; 416];
    let mut put = |at: usize, bytes: usize, v: u64| b[at..at + bytes].copy_from_slice(&v.to_le_bytes()[..bytes]);
    put(0, 2, cw as u64);
    put(2, 2, sw as u64);
    put(4, 2, used as u64);
    put(24, 4, c.mxcsr as u64);
    put(28, 4, 0xffff);
    for (i, (m, se)) in st.into_iter().enumerate() {
        put(32 + i * 16, 8, m);
        put(40 + i * 16, 2, se as u64);
    }
    for (i, v) in c.xmm.into_iter().enumerate() {
        put(160 + i * 8, 8, v);
    }
    b
}

/// The CPU's state from such bytes; false, and nothing taken, if MXCSR has a bit
/// that does not exist.
pub(super) fn fx_take(c: &mut super::Cpu, b: &[u8; 416]) -> bool {
    let get = |at: usize, bytes: usize| {
        let mut v = [0u8; 8];
        v[..bytes].copy_from_slice(&b[at..at + bytes]);
        u64::from_le_bytes(v)
    };
    let mxcsr = get(24, 4);
    if mxcsr & 0xffff_0000 != 0 {
        return false;
    }
    c.mxcsr = mxcsr as u32;
    let st = std::array::from_fn(|i| (get(32 + i * 16, 8), get(40 + i * 16, 2) as u16));
    c.x87.fx_set(get(0, 2) as u16, get(2, 2) as u16, get(4, 2) as u8, st);
    for i in 0..32 {
        c.xmm[i] = get(160 + i * 8, 8);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_of_the_table_is_reached_by_its_prefix_and_opcode() {
        for (map, (_, rows)) in MAPS.iter().enumerate() {
            for row in *rows {
                assert!(row.pp < 4 && !row.name.is_empty());
                assert!(map != 0 || is(row.op), "{}: the interpreter does not hand its opcode to this file", row.name);
                let found = find(map, row.pp, row.op).expect(row.name);
                assert!(std::ptr::eq(found, row), "{}: another row is found for it", row.name);
            }
        }
        // And nothing where there is no row: MOVAPS behind F3h is no instruction,
        // and PSHUFB without a prefix is of MMX registers.
        assert!(find(0, 2, 0x28).is_none());
        assert!(find(1, 0, 0x00).is_none());
    }
}
