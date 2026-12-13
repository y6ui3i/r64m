//! SSE and SSE2: sixteen XMM registers and MXCSR.
//!
//! - An XMM register is two 64-bit words, low then high (`xmm[2i]` and `xmm[2i + 1]`).
//! - An MMX register is the low 64 bits of the x87's register of its number
//!   (`x87.rs`); the rows without a prefix that name one are R118's.
//! - Floats are `soft`'s: whole-number arithmetic under MXCSR as it is (its rounding,
//!   its two bits for denormals), raising its six flags (R116). No exception is
//!   delivered: the masks are taken to be set.
//! - A whole vector in memory is at a multiple of 16 for every legacy form but the
//!   few that say otherwise, and at any address behind VEX but for the aligned
//!   moves: `Run::at_a_multiple` (R119).
//!
//! All of it is as g64m has it, which is as the real CPU's traces have it.

use super::{sx, Run, Stop, ARITH, CF, R, RAX, RCX, RDI, RDX, ZF};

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

// All of it is `soft`'s (R116): done on whole numbers under MXCSR as it is, with the six
// flags. MXCSR and what an instruction raises are kept here while a row runs, so that
// the functions below need not be handed them.
/// The kernel's code for a SIMD floating-point exception, from the flags MXCSR has
/// raised that it does not mask, in the order the kernel looks at them (R164).
pub fn simd_code(mxcsr: u32) -> i32 {
    let err = mxcsr & !(mxcsr >> 7) & 0x3f;
    if err & 0x01 != 0 {
        7 // FPE_FLTINV
    } else if err & 0x04 != 0 {
        3 // FPE_FLTDIV
    } else if err & 0x08 != 0 {
        4 // FPE_FLTOVF
    } else if err & 0x12 != 0 {
        5 // FPE_FLTUND
    } else if err & 0x20 != 0 {
        6 // FPE_FLTRES
    } else {
        0
    }
}

thread_local! { static MX: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0x1f80, 0)) }; }

fn mxcsr() -> u32 {
    MX.get().0
}

fn raised<T>((value, flags): (T, u32)) -> T {
    let (mxcsr, so_far) = MX.get();
    MX.set((mxcsr, so_far | flags));
    value
}

/// The arithmetic of one opcode on the bits of two singles (the low halves of `a` and
/// `b`): add, subtract, multiply, divide and the square root, rounded as MXCSR says;
/// the smaller and the larger; and the two reciprocals, which are the CPU's own
/// tables (R103) and raise nothing.
fn far32(op: u8, a: u64, b: u64) -> u64 {
    use super::soft::{self, Op};
    let (a, b) = (a & LOW32, b & LOW32);
    match op {
        0x52 => super::approx::rsqrt(b as u32) as u64,
        0x53 => super::approx::rcp(b as u32) as u64,
        0x5d | 0x5f => raised(soft::min_max(32, op == 0x5f, a, b, mxcsr())),
        _ => {
            let op = match op {
                0x58 => Op::Add,
                0x59 => Op::Mul,
                0x5c => Op::Sub,
                0x5e => Op::Div,
                _ => Op::Sqrt,
            };
            raised(soft::single(op, a as u32, b as u32, mxcsr())) as u64
        }
    }
}

/// The same for two doubles.
fn far64(op: u8, a: u64, b: u64) -> u64 {
    use super::soft::{self, Op};
    match op {
        0x5d | 0x5f => raised(soft::min_max(64, op == 0x5f, a, b, mxcsr())),
        _ => {
            let op = match op {
                0x58 => Op::Add,
                0x59 => Op::Mul,
                0x5c => Op::Sub,
                0x5e => Op::Div,
                _ => Op::Sqrt,
            };
            raised(soft::double(op, a, b, mxcsr()))
        }
    }
}

/// Does a comparison by a predicate (of five bits: the legacy encoding has three of
/// them) hold of two numbers of `bits` bits?
fn holds(bits: u32, predicate: u64, a: u64, b: u64) -> bool {
    raised(super::soft::compare(bits, predicate as u32, a, b, mxcsr()))
}

/// A double's bits as a single's, and a single's (in the low half) as a double's.
fn cvt_ds(q: u64) -> u64 {
    raised(super::soft::convert(32, q, mxcsr()))
}

fn cvt_sd(q: u64) -> u64 {
    raised(super::soft::convert(64, q & LOW32, mxcsr()))
}

/// A 32-bit integer in the low half of `v` as a single's bits, and as a double's.
fn i32_single(v: u64) -> u64 {
    raised(super::soft::from_integer(32, v as i32 as i64, mxcsr()))
}

fn i32_double(v: u64) -> u64 {
    raised(super::soft::from_integer(64, v as i32 as i64, mxcsr()))
}

/// A number of `bits` bits as a whole number of `width`: rounded as MXCSR says, or
/// cut off; what does not fit is the "integer indefinite".
fn to_int(bits: u32, x: u64, width: u32, cut: bool) -> u64 {
    raised(super::soft::integer(bits, x, width, cut, mxcsr()))
}

impl Run<'_> {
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
    fn group15(&mut self, f: &Form) -> R<()> {
        self.modrm(0)?;
        let field = self.reg & 7;
        // Behind VEX there are LDMXCSR and STMXCSR alone.
        if f.vex && (self.md == 3 || !matches!(field, 2 | 3)) {
            return Err(Stop::Undefined);
        }
        // Behind F3h with a register, the first four are FSGSBASE's (R117): the base of
        // FS or GS to a general register, or from one; 64 bits with REX.W, the low 32
        // without (a base written so has its upper half zero). A base that is not an
        // address a program can have is a general protection fault.
        if !f.vex && f.pp == 2 && self.md == 3 && field < 4 {
            if super::v1() {
                return Err(Stop::Undefined);
            }
            let low = if f.w { !0 } else { LOW32 };
            if field < 2 {
                self.c.reg[self.rm] = if field == 0 { self.c.fs_base } else { self.c.gs_base } & low;
            } else {
                let base = self.c.reg[self.rm] & low;
                if (base as i64) << 16 >> 16 != base as i64 {
                    return Err(Stop::Protection);
                }
                if field == 2 {
                    self.c.fs_base = base;
                } else {
                    self.c.gs_base = base;
                }
            }
            return Ok(());
        }
        // With a register: the three fences; the other five are no instructions
        // (hal, R114).
        if self.md == 3 {
            // MFENCE lets no store of this thread's wait behind a later load, which
            // is the one thing x86 otherwise allows: the host's full barrier (R271:
            // it did nothing, and a store made plainly before it was seen to wait).
            // LFENCE and SFENCE ask nothing that the order kept anyway does not give.
            if field == 6 {
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            }
            return if field < 5 { Err(Stop::Undefined) } else { Ok(()) };
        }
        match field {
            0 => self.fxsave()?,
            1 => {
                self.fxrstor()?;
                self.c.in_use |= 3;
            }
            2 => {
                self.c.mxcsr = self.rd(self.ea, 32)? as u32 & 0xffff;
                self.c.in_use |= 2;
            }
            3 => {
                self.wr(self.ea, 32, self.c.mxcsr as u64)?;
                self.c.in_use |= 2;
            }
            4..=6 if super::v1() => return Err(Stop::Undefined),
            4 => self.xsave(false)?,
            5 => self.xrstor()?,
            6 => self.xsave(true)?,
            _ => {}
        }
        Ok(())
    }

    /// What XSAVE says is in use: the upper halves' part in use says SSE's is too.
    fn in_use(&self) -> u64 {
        (self.c.in_use | (self.c.in_use & 4) >> 1) as u64
    }

    /// XSAVE, and XSAVEOPT (`only_used`): the parts of the state that EDX:EAX asks
    /// for, of the three there are, into an area at a multiple of 64 bytes. FXSAVE's
    /// 512 bytes hold the x87 and SSE; a header of 64 follows, whose first word says
    /// which parts are in use (the asked-for bits of it alone are written); then the
    /// sixteen upper halves at byte 576. MXCSR and its mask are written if SSE or
    /// the upper halves are asked for. XSAVE writes a part asked for whether it is in
    /// use or not; XSAVEOPT only if it is. (XSAVEOPT may also leave out what has not
    /// changed since a restore from the same area, which is not done here.) All as
    /// hal's CPU does it (R114).
    fn xsave(&mut self, only_used: bool) -> R<()> {
        if self.ea % 64 != 0 {
            return Err(Stop::Protection);
        }
        let asked = (self.c.reg[RAX] & 0xffff_ffff | self.c.reg[RDX] << 32) & 7;
        let written = if only_used { asked & self.in_use() } else { asked };
        let image = fx_image(self.c);
        let piece = |run: &mut Self, from: usize, to: usize| run.m.write_bytes(run.ea.wrapping_add(from as u64), &image[from..to]);
        if written & 1 != 0 {
            piece(self, 0, 24)?;
            piece(self, 32, 160)?;
        }
        if asked & 6 != 0 {
            piece(self, 24, 32)?;
        }
        if written & 2 != 0 {
            piece(self, 160, 416)?;
        }
        if written & 4 != 0 {
            for i in 0..32 {
                self.wr(self.ea.wrapping_add(576 + 8 * i as u64), 64, self.c.ymm[i])?;
            }
        }
        let header = self.ea.wrapping_add(512);
        let old = self.rd(header, 64)?;
        self.wr(header, 64, old & !asked | self.in_use() & asked)
    }

    /// XRSTOR: each part that EDX:EAX asks for is loaded from the area if its bit is
    /// set in the header's first word, and made as a new program has it if not; and
    /// is then in use, or not, as that bit says. MXCSR is loaded if SSE or the upper
    /// halves are asked for. A header that names a part there is not, or has
    /// anything in its next two words, is a general protection fault.
    fn xrstor(&mut self) -> R<()> {
        if self.ea % 64 != 0 {
            return Err(Stop::Protection);
        }
        let mut area = [0u8; 576];
        self.m.read_bytes(self.ea, &mut area)?;
        let word = |at: usize| u64::from_le_bytes(area[at..at + 8].try_into().unwrap());
        let bits = word(512);
        // The header's first word may name only parts there are, and its next two
        // are to be zero. (The five after those are not looked at: so an Ivy Bridge
        // does, each byte asked of hal, R114.)
        if bits & !7 != 0 || area[520..536].iter().any(|&b| b != 0) {
            return Err(Stop::Protection);
        }
        let asked = (self.c.reg[RAX] & 0xffff_ffff | self.c.reg[RDX] << 32) & 7;
        let mxcsr = word(24) as u32;
        if asked & 6 != 0 && mxcsr & 0xffff_0000 != 0 {
            return Err(Stop::Protection);
        }
        // The upper halves are read before anything is changed: a fault leaves all.
        let mut upper = [0u64; 32];
        if asked & bits & 4 != 0 {
            for (i, u) in upper.iter_mut().enumerate() {
                *u = self.rd(self.ea.wrapping_add(576 + 8 * i as u64), 64)?;
            }
        }
        if asked & 6 != 0 {
            self.c.mxcsr = mxcsr;
        }
        if asked & 1 != 0 {
            if bits & 1 != 0 {
                let st = std::array::from_fn(|i| (word(32 + i * 16), word(40 + i * 16) as u16));
                self.c.x87.fx_set(word(0) as u16, (word(0) >> 16) as u16, (word(0) >> 32) as u8, st);
            } else {
                self.c.x87 = super::x87::X87::new();
            }
        }
        if asked & 2 != 0 {
            for i in 0..32 {
                self.c.xmm[i] = if bits & 2 != 0 { word(160 + i * 8) } else { 0 };
            }
        }
        if asked & 4 != 0 {
            self.c.ymm = upper;
        }
        self.c.in_use = self.c.in_use & !(asked as u8) | (bits & asked) as u8;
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
    /// the first source.
    v: Option<usize>,
    /// The encoding is VEX: the bits above the vector are zeroed in a register that
    /// is written. The legacy encoding leaves them.
    vex: bool,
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
    /// The same, the second 32, 64 or 16 bits where it is memory.
    VWs,
    VWd,
    VWw,
    /// The same, with XMM0 a third operand that is not written in the instruction.
    VW0,
    /// The same behind VEX, with a fourth register named in the byte's high half.
    VW4,
    /// An XMM register; 128 bits of memory, never a register.
    VM,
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
    /// The two strings of SSE4.2's comparisons: an XMM register; an XMM register or
    /// 128 bits of memory; and, not written in the instruction, RAX and RDX for
    /// their lengths, RCX or XMM0 for the answer.
    Str,
    /// A general register of 32 or 64 bits; a general register or memory of 8, 16,
    /// 32 or 64 bits (CRC32).
    GE,
    // With MMX registers (R118):
    /// An MMX register; an MMX register or 64 bits of memory.
    PQ,
    /// An MMX register or 64 bits of memory; an MMX register: a store.
    QP,
    /// 64 bits of memory only; an MMX register (MOVNTQ).
    MP,
    /// An MMX register; a general register or memory, 32 bits or 64 with REX.W.
    PE,
    /// A general register or memory; an MMX register.
    EP,
    /// An MMX register; a general register or 16 bits of memory (PINSRW).
    PEw,
    /// A general register; an MMX register, never memory.
    GN,
    /// An MMX register; another, never memory (MASKMOVQ, which stores at RDI).
    PN,
    /// An MMX register named by r/m, with the opcode's kind in ModRM's middle field.
    N,
    /// An MMX register; an XMM register or memory (128 bits, or 64).
    PW,
    PWd,
    /// An XMM register; an MMX register or 64 bits of memory.
    VQ,
    /// An XMM register; an MMX register (MOVQ2DQ). An MMX register; an XMM one
    /// (MOVDQ2Q).
    VN,
    PU,
    // Of general registers alone (R233):
    /// A general register; another, named by VEX.vvvv where the row names one; a
    /// general register or memory. 32 bits, or 64 with VEX.W.
    GBE,
    /// A general register named by VEX.vvvv; a general register or memory; the
    /// opcode's kind in ModRM's middle field (BLSR, BLSMSK, BLSI).
    BE,
    /// A general register; memory only, of 16, 32 or 64 bits (MOVBE's load).
    GM,
    /// Not of one form: read by the instruction's own function (group 15).
    Own,
}

/// The encodings a row has, and what its VEX forms are like.
const LEGACY: u8 = 1;
/// VEX with a vector of 128 bits, and of 256.
const X: u8 = 2;
const Y: u8 = 4;
/// VEX.vvvv names the first source. (Without this it is to be 1111b.)
const N: u8 = 8;
/// VEX.L is not looked at: a scalar instruction.
const LIG: u8 = 16;
/// VEX.vvvv names the first source only where r/m is a register (MOVSS and MOVSD).
const NR: u8 = 32;
/// The legacy form takes a whole vector in memory at any address: the moves that
/// say so, and the comparisons of strings. (Every other legacy form whose operand
/// in memory is a whole vector is refused, with a general protection fault, where
/// the address is not a multiple of 16: R119.)
const U: u8 = 64;
/// The VEX forms too ask for an address that is a multiple of the vector's length:
/// the aligned moves. (No other VEX form does.)
const A: u8 = 128;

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
    /// Since which CPU the row is an instruction: 0 an Ivy Bridge (and what it has
    /// of the older CPU's), 1 a Haswell (R233). To a CPU before it the row is not
    /// there.
    since: u8,
    /// The encodings the row has more since a Haswell (R235): the 256 bits of the
    /// integer rows, which AVX2 added. To an Ivy Bridge they are no instruction.
    later: u8,
}

impl Row {
    /// The same row, an instruction since a Haswell.
    const fn haswell(mut self) -> Row {
        self.since = 1;
        self
    }

    /// The same row, with a form of 256 bits since a Haswell (AVX2).
    const fn wider(mut self) -> Row {
        self.later = Y;
        self
    }

    /// The same row, which since a Haswell does not look at the length behind VEX
    /// (R238: the four conversions of a scalar to a general register, which an Ivy
    /// Bridge refuses with the length's bit set, R111; the machine asked as a
    /// Haswell runs them, as the manual says).
    const fn any_length(mut self) -> Row {
        self.later = LIG;
        self
    }

    /// The encodings the row has to the CPU r64m is asked to be.
    fn forms(&self) -> u8 {
        if super::haswell() { self.enc | self.later } else { self.enc }
    }

    /// The same row with VEX forms.
    const fn vex(mut self, forms: u8) -> Row {
        self.enc |= forms;
        self
    }

    /// The same row with VEX forms and no legacy one: an instruction of AVX's own.
    const fn only(mut self, forms: u8) -> Row {
        self.enc = forms;
        self
    }

    /// The same row, its memory operand at any address.
    const fn unaligned(mut self) -> Row {
        self.enc |= U;
        self
    }

    /// The same row, its memory operand at a multiple of its length behind VEX too.
    const fn aligned(mut self) -> Row {
        self.enc |= A;
        self
    }
}

const fn row(pp: u8, op: u8, name: &'static str, ops: Ops, run: Do) -> Row {
    Row { pp, op, enc: LEGACY, ops, after: After::Modrm, name, run, since: 0, later: 0 }
}

const fn byte(pp: u8, op: u8, name: &'static str, ops: Ops, run: Do) -> Row {
    Row { pp, op, enc: LEGACY, ops, after: After::ModrmByte, name, run, since: 0, later: 0 }
}

const fn own(pp: u8, op: u8, name: &'static str, run: Do) -> Row {
    Row { pp, op, enc: LEGACY, ops: Ops::Own, after: After::Own, name, run, since: 0, later: 0 }
}

/// The map behind 0Fh.
#[rustfmt::skip]
pub(super) static MAP_0F: &[Row] = &[
    // MMX (R118): the rows without a prefix are of MMX registers.
    row(0, 0x60, "punpcklbw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x61, "punpcklwd of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x62, "punpckldq of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x63, "packsswb of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x64, "pcmpgtb of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x65, "pcmpgtw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x66, "pcmpgtd of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x67, "packuswb of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x68, "punpckhbw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x69, "punpckhwd of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x6a, "punpckhdq of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x6b, "packssdw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x74, "pcmpeqb of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x75, "pcmpeqw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x76, "pcmpeqd of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xd1, "psrlw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xd2, "psrld of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xd3, "psrlq of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xd4, "paddq of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xd5, "pmullw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xd8, "psubusb of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xd9, "psubusw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xda, "pminub of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xdb, "pand of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xdc, "paddusb of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xdd, "paddusw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xde, "pmaxub of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xdf, "pandn of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xe0, "pavgb of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xe1, "psraw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xe2, "psrad of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xe3, "pavgw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xe4, "pmulhuw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xe5, "pmulhw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xe8, "psubsb of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xe9, "psubsw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xea, "pminsw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xeb, "por of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xec, "paddsb of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xed, "paddsw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xee, "pmaxsw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xef, "pxor of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xf1, "psllw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xf2, "pslld of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xf3, "psllq of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xf4, "pmuludq of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xf5, "pmaddwd of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xf6, "psadbw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xf8, "psubb of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xf9, "psubw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xfa, "psubd of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xfb, "psubq of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xfc, "paddb of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xfd, "paddw of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0xfe, "paddd of MMX registers", Ops::PQ, |r, f| r.mmx(f)),
    row(0, 0x6e, "movd, movq to an MMX register", Ops::PE, |r, f| r.mmx(f)),
    row(0, 0x6f, "movq to an MMX register", Ops::PQ, |r, f| r.mmx(f)),
    byte(0, 0x70, "pshufw", Ops::PQ, |r, f| r.mmx(f)),
    byte(0, 0x71, "psrlw, psraw, psllw of an MMX register by a constant", Ops::N, |r, f| r.mmx(f)),
    byte(0, 0x72, "psrld, psrad, pslld of an MMX register by a constant", Ops::N, |r, f| r.mmx(f)),
    byte(0, 0x73, "psrlq, psllq of an MMX register by a constant", Ops::N, |r, f| r.mmx(f)),
    row(0, 0x7e, "movd, movq from an MMX register", Ops::EP, |r, f| r.mmx(f)),
    row(0, 0x7f, "movq from an MMX register", Ops::QP, |r, f| r.mmx(f)),
    byte(0, 0xc4, "pinsrw of an MMX register", Ops::PEw, |r, f| r.mmx(f)),
    byte(0, 0xc5, "pextrw of an MMX register", Ops::GN, |r, f| r.mmx(f)),
    row(0, 0xd7, "pmovmskb of an MMX register", Ops::GN, |r, f| r.mmx(f)),
    row(0, 0xe7, "movntq", Ops::MP, |r, f| r.mmx(f)),
    row(0, 0xf7, "maskmovq", Ops::PN, |r, f| r.mmx(f)),
    row(0, 0x2a, "cvtpi2ps", Ops::VQ, |r, f| r.mmx_floats(f)),
    row(1, 0x2a, "cvtpi2pd", Ops::VQ, |r, f| r.mmx_floats(f)),
    row(0, 0x2c, "cvttps2pi", Ops::PWd, |r, f| r.mmx_floats(f)),
    row(1, 0x2c, "cvttpd2pi", Ops::PW, |r, f| r.mmx_floats(f)),
    row(0, 0x2d, "cvtps2pi", Ops::PWd, |r, f| r.mmx_floats(f)),
    row(1, 0x2d, "cvtpd2pi", Ops::PW, |r, f| r.mmx_floats(f)),
    row(2, 0xd6, "movq2dq", Ops::VN, |r, f| r.mmx(f)),
    row(3, 0xd6, "movdq2q", Ops::PU, |r, f| r.mmx(f)),
    // EMMS; and behind VEX, AVX's own (R112): VZEROUPPER is the form of 128 bits,
    // VZEROALL of 256.
    own(0, 0x77, "emms; vzeroupper, vzeroall", |r, f| r.vzero(f)).vex(X | Y),
    // SSE3 (R106).
    row(2, 0x12, "movsldup", Ops::VW, |r, f| r.movdup(f)).vex(X | Y), row(3, 0x12, "movddup", Ops::VWd, |r, f| r.movdup(f)).vex(X | Y),
    row(2, 0x16, "movshdup", Ops::VW, |r, f| r.movdup(f)).vex(X | Y),
    row(1, 0x7c, "haddpd", Ops::VW, |r, f| r.sse3(f)).vex(X | Y | N), row(3, 0x7c, "haddps", Ops::VW, |r, f| r.sse3(f)).vex(X | Y | N),
    row(1, 0x7d, "hsubpd", Ops::VW, |r, f| r.sse3(f)).vex(X | Y | N), row(3, 0x7d, "hsubps", Ops::VW, |r, f| r.sse3(f)).vex(X | Y | N),
    row(1, 0xd0, "addsubpd", Ops::VW, |r, f| r.sse3(f)).vex(X | Y | N), row(3, 0xd0, "addsubps", Ops::VW, |r, f| r.sse3(f)).vex(X | Y | N),
    row(3, 0xf0, "lddqu", Ops::VM, |r, f| r.movntdqa(f)).vex(X | Y).unaligned(),
    row(0, 0x10, "movups", Ops::VW, |r, f| r.mov_in(f)).vex(X | Y).unaligned(), row(1, 0x10, "movupd", Ops::VW, |r, f| r.mov_in(f)).vex(X | Y).unaligned(),
    row(2, 0x10, "movss", Ops::VWs, |r, f| r.mov_in(f)).vex(X | NR | LIG), row(3, 0x10, "movsd", Ops::VWd, |r, f| r.mov_in(f)).vex(X | NR | LIG),
    row(0, 0x11, "movups", Ops::WV, |r, f| r.mov_out(f)).vex(X | Y).unaligned(), row(1, 0x11, "movupd", Ops::WV, |r, f| r.mov_out(f)).vex(X | Y).unaligned(),
    row(2, 0x11, "movss", Ops::WVs, |r, f| r.mov_out(f)).vex(X | NR | LIG), row(3, 0x11, "movsd", Ops::WVd, |r, f| r.mov_out(f)).vex(X | NR | LIG),
    row(0, 0x12, "movlps, movhlps", Ops::VWd, |r, f| r.movl_in(f)).vex(X | N), row(1, 0x12, "movlpd", Ops::VMd, |r, f| r.movl_in(f)).vex(X | N),
    row(0, 0x13, "movlps", Ops::MVd, |r, f| r.movl_out(f)).vex(X), row(1, 0x13, "movlpd", Ops::MVd, |r, f| r.movl_out(f)).vex(X),
    row(0, 0x14, "unpcklps", Ops::VW, |r, f| r.unpck(f)).vex(X | Y | N), row(1, 0x14, "unpcklpd", Ops::VW, |r, f| r.unpck(f)).vex(X | Y | N),
    row(0, 0x15, "unpckhps", Ops::VW, |r, f| r.unpck(f)).vex(X | Y | N), row(1, 0x15, "unpckhpd", Ops::VW, |r, f| r.unpck(f)).vex(X | Y | N),
    row(0, 0x16, "movhps, movlhps", Ops::VWd, |r, f| r.movh_in(f)).vex(X | N), row(1, 0x16, "movhpd", Ops::VMd, |r, f| r.movh_in(f)).vex(X | N),
    row(0, 0x17, "movhps", Ops::MVd, |r, f| r.movh_out(f)).vex(X), row(1, 0x17, "movhpd", Ops::MVd, |r, f| r.movh_out(f)).vex(X),
    row(0, 0x28, "movaps", Ops::VW, |r, f| r.mov_whole_in(f)).vex(X | Y).aligned(), row(1, 0x28, "movapd", Ops::VW, |r, f| r.mov_whole_in(f)).vex(X | Y).aligned(),
    row(0, 0x29, "movaps", Ops::WV, |r, f| r.mov_whole_out(f)).vex(X | Y).aligned(), row(1, 0x29, "movapd", Ops::WV, |r, f| r.mov_whole_out(f)).vex(X | Y).aligned(),
    row(2, 0x2a, "cvtsi2ss", Ops::VE, |r, f| r.cvtsi2(f)).vex(X | N | LIG), row(3, 0x2a, "cvtsi2sd", Ops::VE, |r, f| r.cvtsi2(f)).vex(X | N | LIG),
    row(0, 0x2b, "movntps", Ops::MV, |r, f| r.mov_past_cache(f)).vex(X | Y).aligned(), row(1, 0x2b, "movntpd", Ops::MV, |r, f| r.mov_past_cache(f)).vex(X | Y).aligned(),
    row(2, 0x2c, "cvttss2si", Ops::GWs, |r, f| r.cvt2si(f)).vex(X).any_length(), row(3, 0x2c, "cvttsd2si", Ops::GWd, |r, f| r.cvt2si(f)).vex(X).any_length(),
    row(2, 0x2d, "cvtss2si", Ops::GWs, |r, f| r.cvt2si(f)).vex(X).any_length(), row(3, 0x2d, "cvtsd2si", Ops::GWd, |r, f| r.cvt2si(f)).vex(X).any_length(),
    row(0, 0x2e, "ucomiss", Ops::VWs, |r, f| r.comi(f)).vex(X | LIG), row(1, 0x2e, "ucomisd", Ops::VWd, |r, f| r.comi(f)).vex(X | LIG),
    row(0, 0x2f, "comiss", Ops::VWs, |r, f| r.comi(f)).vex(X | LIG), row(1, 0x2f, "comisd", Ops::VWd, |r, f| r.comi(f)).vex(X | LIG),
    row(0, 0x50, "movmskps", Ops::GU, |r, f| r.movmsk(f)).vex(X | Y), row(1, 0x50, "movmskpd", Ops::GU, |r, f| r.movmsk(f)).vex(X | Y),
    row(0, 0x51, "sqrtps", Ops::VW, |r, f| r.arith(f)).vex(X | Y), row(1, 0x51, "sqrtpd", Ops::VW, |r, f| r.arith(f)).vex(X | Y),
    row(2, 0x51, "sqrtss", Ops::VWs, |r, f| r.arith(f)).vex(X | N | LIG), row(3, 0x51, "sqrtsd", Ops::VWd, |r, f| r.arith(f)).vex(X | N | LIG),
    row(0, 0x52, "rsqrtps", Ops::VW, |r, f| r.arith(f)).vex(X | Y), row(2, 0x52, "rsqrtss", Ops::VWs, |r, f| r.arith(f)).vex(X | N | LIG),
    row(0, 0x53, "rcpps", Ops::VW, |r, f| r.arith(f)).vex(X | Y), row(2, 0x53, "rcpss", Ops::VWs, |r, f| r.arith(f)).vex(X | N | LIG),
    row(0, 0x54, "andps", Ops::VW, |r, f| r.logic(f)).vex(X | Y | N), row(1, 0x54, "andpd", Ops::VW, |r, f| r.logic(f)).vex(X | Y | N),
    row(0, 0x55, "andnps", Ops::VW, |r, f| r.logic(f)).vex(X | Y | N), row(1, 0x55, "andnpd", Ops::VW, |r, f| r.logic(f)).vex(X | Y | N),
    row(0, 0x56, "orps", Ops::VW, |r, f| r.logic(f)).vex(X | Y | N), row(1, 0x56, "orpd", Ops::VW, |r, f| r.logic(f)).vex(X | Y | N),
    row(0, 0x57, "xorps", Ops::VW, |r, f| r.logic(f)).vex(X | Y | N), row(1, 0x57, "xorpd", Ops::VW, |r, f| r.logic(f)).vex(X | Y | N),
    row(0, 0x58, "addps", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N), row(1, 0x58, "addpd", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N),
    row(2, 0x58, "addss", Ops::VWs, |r, f| r.arith(f)).vex(X | N | LIG), row(3, 0x58, "addsd", Ops::VWd, |r, f| r.arith(f)).vex(X | N | LIG),
    row(0, 0x59, "mulps", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N), row(1, 0x59, "mulpd", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N),
    row(2, 0x59, "mulss", Ops::VWs, |r, f| r.arith(f)).vex(X | N | LIG), row(3, 0x59, "mulsd", Ops::VWd, |r, f| r.arith(f)).vex(X | N | LIG),
    row(0, 0x5a, "cvtps2pd", Ops::VWd, |r, f| r.cvt_floats(f)).vex(X | Y), row(1, 0x5a, "cvtpd2ps", Ops::VW, |r, f| r.cvt_floats(f)).vex(X | Y),
    row(2, 0x5a, "cvtss2sd", Ops::VWs, |r, f| r.cvt_floats(f)).vex(X | N | LIG), row(3, 0x5a, "cvtsd2ss", Ops::VWd, |r, f| r.cvt_floats(f)).vex(X | N | LIG),
    row(0, 0x5b, "cvtdq2ps", Ops::VW, |r, f| r.cvt_dq_ps(f)).vex(X | Y), row(1, 0x5b, "cvtps2dq", Ops::VW, |r, f| r.cvt_dq_ps(f)).vex(X | Y),
    row(2, 0x5b, "cvttps2dq", Ops::VW, |r, f| r.cvt_dq_ps(f)).vex(X | Y),
    row(0, 0x5c, "subps", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N), row(1, 0x5c, "subpd", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N),
    row(2, 0x5c, "subss", Ops::VWs, |r, f| r.arith(f)).vex(X | N | LIG), row(3, 0x5c, "subsd", Ops::VWd, |r, f| r.arith(f)).vex(X | N | LIG),
    row(0, 0x5d, "minps", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N), row(1, 0x5d, "minpd", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N),
    row(2, 0x5d, "minss", Ops::VWs, |r, f| r.arith(f)).vex(X | N | LIG), row(3, 0x5d, "minsd", Ops::VWd, |r, f| r.arith(f)).vex(X | N | LIG),
    row(0, 0x5e, "divps", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N), row(1, 0x5e, "divpd", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N),
    row(2, 0x5e, "divss", Ops::VWs, |r, f| r.arith(f)).vex(X | N | LIG), row(3, 0x5e, "divsd", Ops::VWd, |r, f| r.arith(f)).vex(X | N | LIG),
    row(0, 0x5f, "maxps", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N), row(1, 0x5f, "maxpd", Ops::VW, |r, f| r.arith(f)).vex(X | Y | N),
    row(2, 0x5f, "maxss", Ops::VWs, |r, f| r.arith(f)).vex(X | N | LIG), row(3, 0x5f, "maxsd", Ops::VWd, |r, f| r.arith(f)).vex(X | N | LIG),
    row(1, 0x60, "punpcklbw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0x61, "punpcklwd", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0x62, "punpckldq", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0x63, "packsswb", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0x64, "pcmpgtb", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0x65, "pcmpgtw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0x66, "pcmpgtd", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0x67, "packuswb", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0x68, "punpckhbw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0x69, "punpckhwd", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0x6a, "punpckhdq", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0x6b, "packssdw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0x6c, "punpcklqdq", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0x6d, "punpckhqdq", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0x6e, "movd, movq", Ops::VE, |r, f| r.mov_from_general(f)).vex(X),
    row(1, 0x6f, "movdqa", Ops::VW, |r, f| r.mov_whole_in(f)).vex(X | Y).aligned(), row(2, 0x6f, "movdqu", Ops::VW, |r, f| r.mov_whole_in(f)).vex(X | Y).unaligned(),
    byte(1, 0x70, "pshufd", Ops::VW, |r, f| r.pshuf(f)).vex(X).wider(), byte(2, 0x70, "pshufhw", Ops::VW, |r, f| r.pshuf(f)).vex(X).wider(),
    byte(3, 0x70, "pshuflw", Ops::VW, |r, f| r.pshuf(f)).vex(X).wider(),
    byte(1, 0x71, "psrlw, psraw, psllw by a constant", Ops::U, |r, f| r.shift_by_constant(f)).vex(X | N).wider(),
    byte(1, 0x72, "psrld, psrad, pslld by a constant", Ops::U, |r, f| r.shift_by_constant(f)).vex(X | N).wider(),
    byte(1, 0x73, "psrlq, psrldq, psllq, pslldq by a constant", Ops::U, |r, f| r.shift_by_constant(f)).vex(X | N).wider(),
    row(1, 0x74, "pcmpeqb", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0x75, "pcmpeqw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0x76, "pcmpeqd", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0x7e, "movd, movq", Ops::EV, |r, f| r.mov_to_general(f)).vex(X), row(2, 0x7e, "movq", Ops::VWd, |r, f| r.movq_in(f)).vex(X),
    row(1, 0x7f, "movdqa", Ops::WV, |r, f| r.mov_whole_out(f)).vex(X | Y).aligned(), row(2, 0x7f, "movdqu", Ops::WV, |r, f| r.mov_whole_out(f)).vex(X | Y).unaligned(),
    own(0, 0xae, "fxsave, fxrstor, ldmxcsr, stmxcsr, the fences, clflush", |r, f| r.group15(f)).vex(X),
    own(1, 0xae, "clflush behind 66h", |r, f| r.group15(f)),
    own(2, 0xae, "group 15 behind F3h", |r, f| r.group15(f)),
    own(3, 0xae, "group 15 behind F2h", |r, f| r.group15(f)),
    byte(0, 0xc2, "cmpps", Ops::VW, |r, f| r.cmp(f)).vex(X | Y | N), byte(1, 0xc2, "cmppd", Ops::VW, |r, f| r.cmp(f)).vex(X | Y | N),
    byte(2, 0xc2, "cmpss", Ops::VWs, |r, f| r.cmp(f)).vex(X | N | LIG), byte(3, 0xc2, "cmpsd", Ops::VWd, |r, f| r.cmp(f)).vex(X | N | LIG),
    row(0, 0xc3, "movnti", Ops::MG, |r, f| r.movnti(f)),
    byte(1, 0xc4, "pinsrw", Ops::VEw, |r, f| r.pinsrw(f)).vex(X | N), byte(1, 0xc5, "pextrw", Ops::GU, |r, f| r.pextrw(f)).vex(X),
    byte(0, 0xc6, "shufps", Ops::VW, |r, f| r.shuf(f)).vex(X | Y | N), byte(1, 0xc6, "shufpd", Ops::VW, |r, f| r.shuf(f)).vex(X | Y | N),
    row(1, 0xd1, "psrlw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xd2, "psrld", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xd3, "psrlq", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xd4, "paddq", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xd5, "pmullw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xd6, "movq", Ops::WVd, |r, f| r.movq_out(f)).vex(X),
    row(1, 0xd7, "pmovmskb", Ops::GU, |r, f| r.pmovmskb(f)).vex(X).wider(), row(1, 0xd8, "psubusb", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xd9, "psubusw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xda, "pminub", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xdb, "pand", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xdc, "paddusb", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xdd, "paddusw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xde, "pmaxub", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xdf, "pandn", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xe0, "pavgb", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xe1, "psraw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xe2, "psrad", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xe3, "pavgw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xe4, "pmulhuw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xe5, "pmulhw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xe6, "cvttpd2dq", Ops::VW, |r, f| r.cvt_dq_pd(f)).vex(X | Y), row(2, 0xe6, "cvtdq2pd", Ops::VWd, |r, f| r.cvt_dq_pd(f)).vex(X | Y),
    row(3, 0xe6, "cvtpd2dq", Ops::VW, |r, f| r.cvt_dq_pd(f)).vex(X | Y),
    row(1, 0xe7, "movntdq", Ops::MV, |r, f| r.mov_past_cache(f)).vex(X | Y).aligned(), row(1, 0xe8, "psubsb", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xe9, "psubsw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xea, "pminsw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xeb, "por", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xec, "paddsb", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xed, "paddsw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xee, "pmaxsw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xef, "pxor", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xf1, "psllw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xf2, "pslld", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xf3, "psllq", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xf4, "pmuludq", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xf5, "pmaddwd", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xf6, "psadbw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xf7, "maskmovdqu", Ops::VU, |r, f| r.maskmov(f)).vex(X),
    row(1, 0xf8, "psubb", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xf9, "psubw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xfa, "psubd", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xfb, "psubq", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xfc, "paddb", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(), row(1, 0xfd, "paddw", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
    row(1, 0xfe, "paddd", Ops::VW, |r, f| r.packed(f)).vex(X | N).wider(),
];

/// The rows, a line each, for `r64m --rows`: the map, the prefix, the opcode, the
/// operands, whether a byte follows, the encodings (`LEGACY` and the rest, added),
/// and the name. The rows of the CPU r64m is asked to be: `--cpu=haswell --rows`
/// lists the later ones too.
pub fn rows() -> String {
    let mut text = String::new();
    for (map, rows) in MAPS {
        for row in rows.iter().filter(|row| row.since == 0 || super::haswell()) {
            text += &format!("{map} {} {:02x} {:?} {} {} {}\n", row.pp, row.op, row.ops, (row.after == After::ModrmByte) as u8, row.forms(), row.name);
        }
    }
    text
}

/// Where each (prefix, opcode) is in a map's rows, one more than its place; 0 for
/// none. Made when r64m is built.
const fn index(rows: &[Row]) -> [u16; 1024] {
    let mut at = [0u16; 1024];
    let mut i = 0;
    while i < rows.len() {
        let key = (rows[i].pp as usize) << 8 | rows[i].op as usize;
        assert!(at[key] == 0, "two rows for one instruction");
        at[key] = i as u16 + 1;
        i += 1;
    }
    at
}

/// The map behind 0F 38h.
#[rustfmt::skip]
pub(super) static MAP_0F38: &[Row] = &[
    // SSSE3 of MMX registers (R118).
    row(0, 0x00, "pshufb of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x01, "phaddw of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x02, "phaddd of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x03, "phaddsw of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x04, "pmaddubsw of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x05, "phsubw of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x06, "phsubd of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x07, "phsubsw of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x08, "psignb of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x09, "psignw of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x0a, "psignd of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x0b, "pmulhrsw of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x1c, "pabsb of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x1d, "pabsw of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(0, 0x1e, "pabsd of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    row(1, 0x00, "pshufb", Ops::VW, |r, f| r.pshufb(f)).vex(X | N).wider(),
    row(1, 0x01, "phaddw", Ops::VW, |r, f| r.across(f)).vex(X | N).wider(), row(1, 0x02, "phaddd", Ops::VW, |r, f| r.across(f)).vex(X | N).wider(),
    row(1, 0x03, "phaddsw", Ops::VW, |r, f| r.across(f)).vex(X | N).wider(), row(1, 0x04, "pmaddubsw", Ops::VW, |r, f| r.pmaddubsw(f)).vex(X | N).wider(),
    row(1, 0x05, "phsubw", Ops::VW, |r, f| r.across(f)).vex(X | N).wider(), row(1, 0x06, "phsubd", Ops::VW, |r, f| r.across(f)).vex(X | N).wider(),
    row(1, 0x07, "phsubsw", Ops::VW, |r, f| r.across(f)).vex(X | N).wider(),
    row(1, 0x08, "psignb", Ops::VW, |r, f| r.psign(f)).vex(X | N).wider(), row(1, 0x09, "psignw", Ops::VW, |r, f| r.psign(f)).vex(X | N).wider(),
    row(1, 0x0a, "psignd", Ops::VW, |r, f| r.psign(f)).vex(X | N).wider(), row(1, 0x0b, "pmulhrsw", Ops::VW, |r, f| r.pmulhrsw(f)).vex(X | N).wider(),
    row(1, 0x1c, "pabsb", Ops::VW, |r, f| r.pabs(f)).vex(X).wider(), row(1, 0x1d, "pabsw", Ops::VW, |r, f| r.pabs(f)).vex(X).wider(),
    row(1, 0x1e, "pabsd", Ops::VW, |r, f| r.pabs(f)).vex(X).wider(),
    // SSE4.1 (R105).
    row(1, 0x10, "pblendvb", Ops::VW0, |r, f| r.blendv(f)), row(1, 0x14, "blendvps", Ops::VW0, |r, f| r.blendv(f)),
    row(1, 0x15, "blendvpd", Ops::VW0, |r, f| r.blendv(f)), row(1, 0x17, "ptest", Ops::VW, |r, f| r.ptest(f)).vex(X | Y),
    row(1, 0x20, "pmovsxbw", Ops::VWd, |r, f| r.pmovx(f)).vex(X).wider(), row(1, 0x21, "pmovsxbd", Ops::VWs, |r, f| r.pmovx(f)).vex(X).wider(),
    row(1, 0x22, "pmovsxbq", Ops::VWw, |r, f| r.pmovx(f)).vex(X).wider(), row(1, 0x23, "pmovsxwd", Ops::VWd, |r, f| r.pmovx(f)).vex(X).wider(),
    row(1, 0x24, "pmovsxwq", Ops::VWs, |r, f| r.pmovx(f)).vex(X).wider(), row(1, 0x25, "pmovsxdq", Ops::VWd, |r, f| r.pmovx(f)).vex(X).wider(),
    row(1, 0x28, "pmuldq", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(), row(1, 0x29, "pcmpeqq", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(),
    row(1, 0x2a, "movntdqa", Ops::VM, |r, f| r.movntdqa(f)).vex(X).aligned().wider(), row(1, 0x2b, "packusdw", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(),
    row(1, 0x30, "pmovzxbw", Ops::VWd, |r, f| r.pmovx(f)).vex(X).wider(), row(1, 0x31, "pmovzxbd", Ops::VWs, |r, f| r.pmovx(f)).vex(X).wider(),
    row(1, 0x32, "pmovzxbq", Ops::VWw, |r, f| r.pmovx(f)).vex(X).wider(), row(1, 0x33, "pmovzxwd", Ops::VWd, |r, f| r.pmovx(f)).vex(X).wider(),
    row(1, 0x34, "pmovzxwq", Ops::VWs, |r, f| r.pmovx(f)).vex(X).wider(), row(1, 0x35, "pmovzxdq", Ops::VWd, |r, f| r.pmovx(f)).vex(X).wider(),
    row(1, 0x38, "pminsb", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(), row(1, 0x39, "pminsd", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(),
    row(1, 0x3a, "pminuw", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(), row(1, 0x3b, "pminud", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(),
    row(1, 0x3c, "pmaxsb", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(), row(1, 0x3d, "pmaxsd", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(),
    row(1, 0x3e, "pmaxuw", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(), row(1, 0x3f, "pmaxud", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(),
    row(1, 0x40, "pmulld", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(), row(1, 0x41, "phminposuw", Ops::VW, |r, f| r.sse41(f)).vex(X),
    // SSE4.2's sum of bytes (R107). (Without F2h these two opcodes are MOVBE, which
    // an Ivy Bridge has not.)
    row(3, 0xf0, "crc32 of a byte", Ops::GE, |r, f| r.crc32(f)), row(3, 0xf1, "crc32", Ops::GE, |r, f| r.crc32(f)),
    // A Haswell's, of general registers alone (R233). MOVBE, which is not behind VEX:
    // without a prefix and behind 66h.
    row(0, 0xf0, "movbe to a register", Ops::GM, |r, f| r.movbe(f)).haswell(), row(1, 0xf0, "movbe to a register of 16 bits", Ops::GM, |r, f| r.movbe(f)).haswell(),
    row(0, 0xf1, "movbe to memory", Ops::MG, |r, f| r.movbe(f)).haswell(), row(1, 0xf1, "movbe to memory of 16 bits", Ops::MG, |r, f| r.movbe(f)).haswell(),
    // AVX2's gathers (R237): their memory is a vector of addresses, which they read
    // from ModRM and SIB themselves.
    own(1, 0x90, "vpgatherdd, vpgatherdq", |r, f| r.gather(f)).only(X | Y | N).haswell(),
    own(1, 0x91, "vpgatherqd, vpgatherqq", |r, f| r.gather(f)).only(X | Y | N).haswell(),
    own(1, 0x92, "vgatherdps, vgatherdpd", |r, f| r.gather(f)).only(X | Y | N).haswell(),
    own(1, 0x93, "vgatherqps, vgatherqpd", |r, f| r.gather(f)).only(X | Y | N).haswell(),
    // AVX2's own (R236).
    row(1, 0x16, "vpermps", Ops::VW, |r, f| r.permvar(f)).only(Y | N).haswell(), row(1, 0x36, "vpermd", Ops::VW, |r, f| r.permvar(f)).only(Y | N).haswell(),
    row(1, 0x45, "vpsrlvd, vpsrlvq", Ops::VW, |r, f| r.varshift(f)).only(X | Y | N).haswell(),
    row(1, 0x46, "vpsravd", Ops::VW, |r, f| r.varshift(f)).only(X | Y | N).haswell(),
    row(1, 0x47, "vpsllvd, vpsllvq", Ops::VW, |r, f| r.varshift(f)).only(X | Y | N).haswell(),
    row(1, 0x58, "vpbroadcastd", Ops::VWs, |r, f| r.vpbroadcast(f)).only(X | Y).haswell(),
    row(1, 0x59, "vpbroadcastq", Ops::VWd, |r, f| r.vpbroadcast(f)).only(X | Y).haswell(),
    row(1, 0x5a, "vbroadcasti128", Ops::VM, |r, f| r.broadcast(f)).only(Y).haswell(),
    row(1, 0x78, "vpbroadcastb", Ops::VWw, |r, f| r.vpbroadcast(f)).only(X | Y).haswell(),
    row(1, 0x79, "vpbroadcastw", Ops::VWw, |r, f| r.vpbroadcast(f)).only(X | Y).haswell(),
    row(1, 0x8c, "vpmaskmovd, vpmaskmovq from memory", Ops::VM, |r, f| r.vmaskmov(f)).only(X | Y | N).haswell(),
    row(1, 0x8e, "vpmaskmovd, vpmaskmovq to memory", Ops::MV, |r, f| r.vmaskmov(f)).only(X | Y | N).haswell(),
    // FMA (R234): a product and a sum rounded once. Singles without VEX.W, doubles
    // with; the odd opcodes are the scalar ones.
    row(1, 0x96, "fmaddsub132", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0x97, "fmsubadd132", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0x98, "fmadd132", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0x99, "fmadd132 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(),
    row(1, 0x9a, "fmsub132", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0x9b, "fmsub132 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(), row(1, 0x9c, "fnmadd132", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0x9d, "fnmadd132 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(),
    row(1, 0x9e, "fnmsub132", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0x9f, "fnmsub132 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(),
    row(1, 0xa6, "fmaddsub213", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xa7, "fmsubadd213", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xa8, "fmadd213", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xa9, "fmadd213 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(),
    row(1, 0xaa, "fmsub213", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xab, "fmsub213 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(), row(1, 0xac, "fnmadd213", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xad, "fnmadd213 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(),
    row(1, 0xae, "fnmsub213", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xaf, "fnmsub213 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(),
    row(1, 0xb6, "fmaddsub231", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xb7, "fmsubadd231", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xb8, "fmadd231", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xb9, "fmadd231 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(),
    row(1, 0xba, "fmsub231", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xbb, "fmsub231 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(), row(1, 0xbc, "fnmadd231", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xbd, "fnmadd231 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(),
    row(1, 0xbe, "fnmsub231", Ops::VW, |r, f| r.fma(f)).only(X | Y | N).haswell(), row(1, 0xbf, "fnmsub231 of scalars", Ops::VWd, |r, f| r.fma(f)).only(X | N | LIG).haswell(),
    // BMI1 and BMI2.
    row(0, 0xf2, "andn", Ops::GBE, |r, f| r.bmi(f)).only(X | N).haswell(),
    row(0, 0xf3, "blsr, blsmsk, blsi", Ops::BE, |r, f| r.bls(f)).only(X | N).haswell(),
    row(0, 0xf5, "bzhi", Ops::GBE, |r, f| r.bmi(f)).only(X | N).haswell(), row(2, 0xf5, "pext", Ops::GBE, |r, f| r.bmi(f)).only(X | N).haswell(),
    row(3, 0xf5, "pdep", Ops::GBE, |r, f| r.bmi(f)).only(X | N).haswell(), row(3, 0xf6, "mulx", Ops::GBE, |r, f| r.bmi(f)).only(X | N).haswell(),
    row(0, 0xf7, "bextr", Ops::GBE, |r, f| r.bmi(f)).only(X | N).haswell(), row(1, 0xf7, "shlx", Ops::GBE, |r, f| r.bmi(f)).only(X | N).haswell(),
    row(2, 0xf7, "sarx", Ops::GBE, |r, f| r.bmi(f)).only(X | N).haswell(), row(3, 0xf7, "shrx", Ops::GBE, |r, f| r.bmi(f)).only(X | N).haswell(),
    // AVX's own (R112).
    row(1, 0x0c, "vpermilps by a register", Ops::VW, |r, f| r.permil(f)).only(X | Y | N),
    row(1, 0x0d, "vpermilpd by a register", Ops::VW, |r, f| r.permil(f)).only(X | Y | N),
    row(1, 0x0e, "vtestps", Ops::VW, |r, f| r.vtest(f)).only(X | Y), row(1, 0x0f, "vtestpd", Ops::VW, |r, f| r.vtest(f)).only(X | Y),
    row(1, 0x18, "vbroadcastss", Ops::VM, |r, f| r.broadcast(f)).only(X | Y),
    row(1, 0x19, "vbroadcastsd", Ops::VM, |r, f| r.broadcast(f)).only(Y),
    row(1, 0x1a, "vbroadcastf128", Ops::VM, |r, f| r.broadcast(f)).only(Y),
    row(1, 0x2c, "vmaskmovps from memory", Ops::VM, |r, f| r.vmaskmov(f)).only(X | Y | N),
    row(1, 0x2d, "vmaskmovpd from memory", Ops::VM, |r, f| r.vmaskmov(f)).only(X | Y | N),
    row(1, 0x2e, "vmaskmovps to memory", Ops::MV, |r, f| r.vmaskmov(f)).only(X | Y | N),
    row(1, 0x2f, "vmaskmovpd to memory", Ops::MV, |r, f| r.vmaskmov(f)).only(X | Y | N),
    // F16C (R113).
    row(1, 0x13, "vcvtph2ps", Ops::VWd, |r, f| r.ph2ps(f)).only(X | Y),
    // AES-NI (R109).
    row(1, 0xdb, "aesimc", Ops::VW, |r, f| r.aes(f)).vex(X), row(1, 0xdc, "aesenc", Ops::VW, |r, f| r.aes(f)).vex(X | N),
    row(1, 0xdd, "aesenclast", Ops::VW, |r, f| r.aes(f)).vex(X | N), row(1, 0xde, "aesdec", Ops::VW, |r, f| r.aes(f)).vex(X | N),
    row(1, 0xdf, "aesdeclast", Ops::VW, |r, f| r.aes(f)).vex(X | N),
    // SSE4.2's packed integer (R106).
    row(1, 0x37, "pcmpgtq", Ops::VW, |r, f| r.sse41(f)).vex(X | N).wider(),
];

/// The map behind 0F 3Ah: every instruction of it has a byte after its operands.
#[rustfmt::skip]
pub(super) static MAP_0F3A: &[Row] = &[
    // SSSE3 of MMX registers (R118).
    byte(0, 0x0f, "palignr of MMX registers", Ops::PQ, |r, f| r.mmx38(f)),
    byte(1, 0x0f, "palignr", Ops::VW, |r, f| r.palignr(f)).vex(X | N).wider(),
    // SSE4.1 (R105).
    byte(1, 0x08, "roundps", Ops::VW, |r, f| r.round(f)).vex(X | Y), byte(1, 0x09, "roundpd", Ops::VW, |r, f| r.round(f)).vex(X | Y),
    byte(1, 0x0a, "roundss", Ops::VWs, |r, f| r.round(f)).vex(X | N | LIG), byte(1, 0x0b, "roundsd", Ops::VWd, |r, f| r.round(f)).vex(X | N | LIG),
    byte(1, 0x0c, "blendps", Ops::VW, |r, f| r.blend(f)).vex(X | Y | N), byte(1, 0x0d, "blendpd", Ops::VW, |r, f| r.blend(f)).vex(X | Y | N),
    byte(1, 0x0e, "pblendw", Ops::VW, |r, f| r.blend(f)).vex(X | N).wider(),
    byte(1, 0x14, "pextrb", Ops::EV, |r, f| r.pextr(f)).vex(X), byte(1, 0x15, "pextrw", Ops::EV, |r, f| r.pextr(f)).vex(X),
    byte(1, 0x16, "pextrd, pextrq", Ops::EV, |r, f| r.pextr(f)).vex(X), byte(1, 0x17, "extractps", Ops::EV, |r, f| r.pextr(f)).vex(X),
    byte(1, 0x20, "pinsrb", Ops::VE, |r, f| r.pinsr(f)).vex(X | N), byte(1, 0x21, "insertps", Ops::VWs, |r, f| r.insertps(f)).vex(X | N),
    byte(1, 0x22, "pinsrd, pinsrq", Ops::VE, |r, f| r.pinsr(f)).vex(X | N),
    byte(1, 0x40, "dpps", Ops::VW, |r, f| r.dot(f)).vex(X | Y | N), byte(1, 0x41, "dppd", Ops::VW, |r, f| r.dot(f)).vex(X | N),
    byte(1, 0x42, "mpsadbw", Ops::VW, |r, f| r.mpsadbw(f)).vex(X | N).wider(),
    // AVX's own (R112).
    byte(1, 0x04, "vpermilps by a byte", Ops::VW, |r, f| r.permil(f)).only(X | Y),
    byte(1, 0x05, "vpermilpd by a byte", Ops::VW, |r, f| r.permil(f)).only(X | Y),
    byte(1, 0x06, "vperm2f128", Ops::VW, |r, f| r.perm2f128(f)).only(Y | N),
    byte(1, 0x18, "vinsertf128", Ops::VW, |r, f| r.insertf128(f)).only(Y | N),
    byte(1, 0x19, "vextractf128", Ops::WV, |r, f| r.extractf128(f)).only(Y),
    // AVX2's own (R236).
    byte(1, 0x00, "vpermq", Ops::VW, |r, f| r.permq(f)).only(Y).haswell(), byte(1, 0x01, "vpermpd", Ops::VW, |r, f| r.permq(f)).only(Y).haswell(),
    byte(1, 0x02, "vpblendd", Ops::VW, |r, f| r.blend(f)).only(X | Y | N).haswell(),
    byte(1, 0x38, "vinserti128", Ops::VW, |r, f| r.insertf128(f)).only(Y | N).haswell(),
    byte(1, 0x39, "vextracti128", Ops::WV, |r, f| r.extractf128(f)).only(Y).haswell(),
    byte(1, 0x46, "vperm2i128", Ops::VW, |r, f| r.perm2f128(f)).only(Y | N).haswell(),
    byte(1, 0x4a, "vblendvps", Ops::VW4, |r, f| r.blendv4(f)).only(X | Y | N),
    byte(1, 0x4b, "vblendvpd", Ops::VW4, |r, f| r.blendv4(f)).only(X | Y | N),
    byte(1, 0x4c, "vpblendvb", Ops::VW4, |r, f| r.blendv4(f)).only(X | N).wider(),
    // F16C (R113).
    byte(1, 0x1d, "vcvtps2ph", Ops::WVd, |r, f| r.ps2ph(f)).only(X | Y),
    // PCLMULQDQ and AES-NI's last (R109).
    byte(1, 0x44, "pclmulqdq", Ops::VW, |r, f| r.pclmulqdq(f)).vex(X | N), byte(1, 0xdf, "aeskeygenassist", Ops::VW, |r, f| r.aeskeygenassist(f)).vex(X),
    // SSE4.2's comparisons of strings (R107).
    byte(1, 0x60, "pcmpestrm", Ops::Str, |r, f| r.pcmpstr(f)).vex(X).unaligned(), byte(1, 0x61, "pcmpestri", Ops::Str, |r, f| r.pcmpstr(f)).vex(X).unaligned(),
    byte(1, 0x62, "pcmpistrm", Ops::Str, |r, f| r.pcmpstr(f)).vex(X).unaligned(), byte(1, 0x63, "pcmpistri", Ops::Str, |r, f| r.pcmpstr(f)).vex(X).unaligned(),
    // A Haswell's (R233).
    byte(3, 0xf0, "rorx", Ops::GBE, |r, f| r.bmi(f)).only(X).haswell(),
];

/// The maps, each with the bytes it is behind as `r64m --rows` writes them.
static MAPS: [(&str, &[Row]); 3] = [("0f", MAP_0F), ("0f38", MAP_0F38), ("0f3a", MAP_0F3A)];

static INDEX_0F: [u16; 1024] = index(MAP_0F);
static INDEX_0F38: [u16; 1024] = index(MAP_0F38);
static INDEX_0F3A: [u16; 1024] = index(MAP_0F3A);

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
        // A row of a later CPU than r64m is asked to be is not there.
        n => Some(&rows[n as usize - 1]).filter(|row| row.since == 0 || super::haswell()),
    }
}

/// Does VEX.W say the elements' width, or is it to be set (AVX2's, R236)? VPSRLV and
/// VPSLLV, VPMASKMOV both ways; VPERMQ and VPERMPD. `map` as VEX numbers it.
fn takes_w(map: u8, pp: u8, op: u8) -> bool {
    pp == 1 && (map == 2 && matches!(op, 0x45 | 0x47 | 0x8c | 0x8e | 0x90..=0x93) || map == 3 && op <= 1)
}

/// Is this FMA's (R234)? Behind 0F 38h and 66h, the opcodes 96h to 9Fh, A6h to AFh
/// and B6h to BFh; `map` as VEX numbers it.
fn is_fma(map: u8, pp: u8, op: u8) -> bool {
    map == 2 && pp == 1 && matches!(op >> 4, 9..=11) && op & 15 >= 6
}

/// DPPS on a lane: the products of the singles whose bit of the byte's high half is
/// set (zero for the others), added, and the sum in each single whose bit of the low
/// half is set, zero in the others.
///
/// The order shows only in which of two operands that are not numbers comes out,
/// the first's always (`far32`), and is the CPU's as found on hal (R105), not the
/// manual's: a product is first source times second; the pairs are added the higher
/// to the lower's left (p1 + p0, p3 + p2); and the two sums are added the low pair
/// first for the result's two low singles, the high pair first for its two high ones.
fn dpps(a: Lane, b: Lane, byte: u64) -> Lane {
    let (x, y) = (elements(a, 32), elements(b, 32));
    let p: Vec<u64> = (0..4).map(|i| if byte >> (4 + i) & 1 != 0 { far32(0x59, x[i] as u64, y[i] as u64) } else { 0 }).collect();
    let (low, high) = (far32(0x58, p[1], p[0]), far32(0x58, p[3], p[2]));
    let sums = [far32(0x58, low, high), far32(0x58, high, low)];
    let out: Vec<i64> = (0..4).map(|i| if byte >> i & 1 != 0 { sums[i / 2] as i64 } else { 0 }).collect();
    lane_from(&out, 32)
}

/// DPPD on a lane, the same with two doubles: the low double of the result is
/// p0 + p1 and the high one p1 + p0.
fn dppd(a: Lane, b: Lane, byte: u64) -> Lane {
    let p: Vec<u64> = (0..2).map(|i| if byte >> (4 + i) & 1 != 0 { far64(0x59, a[i], b[i]) } else { 0 }).collect();
    [if byte & 1 != 0 { far64(0x58, p[0], p[1]) } else { 0 }, if byte & 2 != 0 { far64(0x58, p[1], p[0]) } else { 0 }]
}

/// SSE3's arithmetic on a lane. ADDSUB: the even elements subtracted, the odd ones
/// added. HADD and HSUB: neighbours added or subtracted, the lower the first operand
/// (which shows in which of two not-numbers comes out), the first source's pairs
/// into the result's low half and the second's into its high half.
fn sse3_lane(op: u8, double: bool, a: Lane, b: Lane) -> Lane {
    const ADD: u8 = 0x58;
    const SUB: u8 = 0x5c;
    let across = if op == 0x7c { ADD } else { SUB };
    if double {
        return match op {
            0xd0 => [far64(SUB, a[0], b[0]), far64(ADD, a[1], b[1])],
            _ => [far64(across, a[0], a[1]), far64(across, b[0], b[1])],
        };
    }
    let (x, y) = (elements(a, 32), elements(b, 32));
    let single = |op: u8, p: i64, q: i64| far32(op, p as u64, q as u64) as i64;
    let out = match op {
        0xd0 => [single(SUB, x[0], y[0]), single(ADD, x[1], y[1]), single(SUB, x[2], y[2]), single(ADD, x[3], y[3])],
        _ => [single(across, x[0], x[1]), single(across, x[2], x[3]), single(across, y[0], y[1]), single(across, y[2], y[3])],
    };
    lane_from(&out, 32)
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
            // An opcode of the table behind a prefix it has no row for: no
            // instruction (each asked of hal, with registers and with memory: R119).
            // And behind 0F 38h and 0F 3Ah every opcode the table has not at all
            // is none either (each asked of hal behind each prefix, R119).
            if map != 0 || (0..4).any(|other| find(map, other, op).is_some()) {
                return Err(Stop::Undefined);
            }
            return Err(self.not_written());
        };
        // LOCK before any of them: no instruction.
        if self.lock {
            return Err(Stop::Undefined);
        }
        // What the older CPU has is behind 0Fh, but for SSE3's rows there (and
        // group 15's later fields, refused where they are done).
        if super::v1() && (map != 0 || matches!((pp, op), (2 | 3, 0x12) | (2, 0x16) | (1 | 3, 0x7c | 0x7d | 0xd0) | (3, 0xf0))) {
            return Err(Stop::Undefined);
        }
        self.align = if row.enc & U != 0 { 0 } else { 15 };
        let f = Form { pp, op, lanes: 1, w: self.rex & 8 != 0, v: None, vex: false };
        self.c.in_use |= Self::marks(row, &f);
        self.under_mxcsr(|run| run.run_row(row, &f))
    }

    /// An instruction behind a VEX prefix: `map` as VEX numbers the maps (1 behind
    /// 0Fh, 2 behind 0F 38h, 3 behind 0F 3Ah), the prefix it stands for, the vector's
    /// length, W, and the register in vvvv.
    pub(super) fn vex(&mut self, map: u8, pp: u8, op: u8, long: bool, w: bool, vvvv: usize) -> R<()> {
        // A map VEX has not on an Ivy Bridge, or an opcode with no row: no
        // instruction. (Every opcode of the three maps, behind each prefix and of
        // each length, was asked of hal: R119. What it runs is in the table.)
        if !(1..=3).contains(&map) || super::v1() {
            return Err(Stop::Undefined);
        }
        let Some(row) = find(map as usize - 1, pp, op) else {
            return Err(Stop::Undefined);
        };
        // The row has a VEX form of this length, or does not look at the length.
        let lanes = match (long, row.forms()) {
            (false, enc) if enc & X != 0 => 1,
            (true, enc) if enc & Y != 0 => 2,
            (true, enc) if enc & X != 0 && enc & LIG != 0 => 1,
            // A length the row has not, the longer or the shorter: no instruction.
            // (Seen on hal for VBROADCASTSD of 128 bits, R112, and for the four
            // conversions of a scalar to a general register, which the manual says
            // do not look at the length: an Ivy Bridge refuses them with L set,
            // R111. For the other rows it is the manual's word.)
            _ => return Err(Stop::Undefined),
        };
        match row.after {
            After::Modrm => self.modrm(0)?,
            After::ModrmByte => self.modrm(1)?,
            After::Own => {}
        }
        // A register in vvvv that the instruction does not use: no instruction. (The
        // field is written upside down, and is to be 1111b: register 0. hal refused
        // sixteen cases that had it otherwise, R110.)
        let named = row.enc & N != 0 || (row.enc & NR != 0 && self.md == 3);
        if !named && vvvv != 0 {
            return Err(Stop::Undefined);
        }
        // W set on an instruction that has no legacy form (AVX's own, and F16C's
        // two): no instruction. (All 21 of them on hal, and no other row: R119.)
        // (Not the rows of general registers, where W is the operand's size, nor
        // FMA's, where it says doubles.)
        // (Nor AVX2's shifts by a vector of counts and masked moves, where it says
        // quads: R236.)
        if w && row.enc & LEGACY == 0 && !matches!(row.ops, Ops::GBE | Ops::BE) && !is_fma(map, pp, op) && !takes_w(map, pp, op) {
            return Err(Stop::Undefined);
        }
        // VPERMQ and VPERMPD are instructions only with it.
        if !w && map == 3 && pp == 1 && op <= 1 {
            return Err(Stop::Undefined);
        }
        self.align = if row.enc & A != 0 { 16 * lanes as u64 - 1 } else { 0 };
        let f = Form { pp, op, lanes, w, v: named.then_some(vvvv), vex: true };
        self.c.in_use |= Self::marks(row, &f);
        self.under_mxcsr(|run| (row.run)(run, &f))
    }

    /// An instruction of the table marks SSE's part of the state as in use, whatever
    /// it does (one that only reads a register too), and with a vector of 256 bits
    /// the upper halves' part as well: so an Ivy Bridge does (R114). Not the two
    /// that zero, nor the rows of group 15 but for LDMXCSR and STMXCSR (those mark
    /// where they are done); the rows of general registers alone were not asked of
    /// the machine and are taken not to.
    fn marks(row: &Row, f: &Form) -> u8 {
        match row.ops {
            Ops::Own | Ops::GE | Ops::MG | Ops::GBE | Ops::BE | Ops::GM => 0,
            // Of MMX registers: the x87's part, whose registers they are (R118); and
            // SSE's too where an XMM register is the other operand.
            Ops::PQ | Ops::QP | Ops::MP | Ops::PE | Ops::EP | Ops::PEw | Ops::GN | Ops::PN | Ops::N => 1,
            Ops::PW | Ops::PWd | Ops::VQ | Ops::VN | Ops::PU => 3,
            _ if f.lanes == 2 => 6,
            _ => 2,
        }
    }

    /// Runs a row with MXCSR as it is where the float functions find it, and adds
    /// to MXCSR what they raised.
    ///
    /// Where MXCSR unmasks an exception (R164), the CPU is kept as it was first: if
    /// the row raised one that is unmasked, it is put back (the destination not
    /// written, as the real CPU leaves it) but for MXCSR's flags, which stay
    /// raised, and the instruction stops with SIMD's floating-point exception.
    fn under_mxcsr(&mut self, run: impl FnOnce(&mut Self) -> R<()>) -> R<()> {
        let unmasked = !(self.c.mxcsr >> 7) & 0x3f;
        let before = (unmasked != 0).then(|| self.c.clone());
        MX.set((self.c.mxcsr, 0));
        let done = run(self);
        let raised = MX.get().1;
        self.c.mxcsr |= raised;
        if let Some(before) = before
            && raised & unmasked != 0
        {
            let mxcsr = self.c.mxcsr;
            *self.c = before;
            self.c.mxcsr = mxcsr;
            return Err(super::Stop::Simd(simd_code(mxcsr)));
        }
        done
    }

    fn run_row(&mut self, row: &Row, f: &Form) -> R<()> {
        match row.after {
            After::Modrm => self.modrm(0)?,
            After::ModrmByte => self.modrm(1)?,
            After::Own => {}
        }
        (row.run)(self, f)
    }

    // ---- What every function reads and writes through ---------------------------------

    /// Lane `k` of register `i`: 0 its XMM register, 1 the 128 bits above.
    #[inline(always)]
    fn lane(&self, i: usize, k: usize) -> Lane {
        if k == 0 { [self.c.xmm[i * 2], self.c.xmm[i * 2 + 1]] } else { [self.c.ymm[i * 2], self.c.ymm[i * 2 + 1]] }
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
        self.at_a_multiple()?;
        let at = self.ea.wrapping_add(16 * k as u64);
        Ok([self.rd(at, 64)?, self.rd(at.wrapping_add(8), 64)?])
    }

    /// A whole vector in memory is where the instruction asks it to be, or the
    /// instruction is refused: a general protection fault, before memory is touched.
    #[inline(always)]
    fn at_a_multiple(&self) -> R<()> {
        if self.ea & self.align != 0 { Err(Stop::Protection) } else { Ok(()) }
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
    /// zeroes them.
    #[inline(always)]
    fn put(&mut self, f: &Form, i: usize, v: [Lane; 2]) {
        self.c.xmm[i * 2] = v[0][0];
        self.c.xmm[i * 2 + 1] = v[0][1];
        if f.lanes == 2 {
            self.c.ymm[i * 2] = v[1][0];
            self.c.ymm[i * 2 + 1] = v[1][1];
        } else if f.vex {
            self.c.ymm[i * 2] = 0;
            self.c.ymm[i * 2 + 1] = 0;
        }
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
        self.at_a_multiple()?;
        // All of it can be written, or none of it is (a store across the end of
        // what is mapped left nothing behind on hal, R119).
        self.m.check(self.ea, 16 * f.lanes as u64, crate::mem::Access::Write)?;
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
        // Behind 66h there is the form from memory alone.
        if self.md == 3 && f.pp == 1 {
            return Err(Stop::Undefined);
        }
        let a = self.first(f, self.reg, 0);
        let low = if self.md == 3 { self.c.xmm[self.rm * 2 + 1] } else { self.rd(self.ea, 64)? };
        self.put128(f, self.reg, [low, a[1]]);
        Ok(())
    }

    fn movl_out(&mut self, _: &Form) -> R<()> {
        if self.md == 3 {
            return Err(Stop::Undefined);
        }
        self.wr(self.ea, 64, self.c.xmm[self.reg * 2])
    }

    /// MOVHPS, MOVHPD, MOVLHPS.
    fn movh_in(&mut self, f: &Form) -> R<()> {
        if self.md == 3 && f.pp == 1 {
            return Err(Stop::Undefined);
        }
        let a = self.first(f, self.reg, 0);
        let high = self.second64()?;
        self.put128(f, self.reg, [a[0], high]);
        Ok(())
    }

    fn movh_out(&mut self, _: &Form) -> R<()> {
        if self.md == 3 {
            return Err(Stop::Undefined);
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
            return Err(Stop::Undefined);
        }
        self.store(f, self.whole(f, self.reg))
    }

    /// An integer in a general register or memory, 32 or 64 bits, to a float.
    fn cvtsi2(&mut self, f: &Form) -> R<()> {
        let v = self.rm_get(Self::gw(f))?;
        let wide = if f.w { v as i64 } else { v as i32 as i64 };
        let a = self.first(f, self.reg, 0);
        let low = if f.pp == 2 { a[0] & !LOW32 | raised(super::soft::from_integer(32, wide, mxcsr())) } else { raised(super::soft::from_integer(64, wide, mxcsr())) };
        self.put128(f, self.reg, [low, a[1]]);
        Ok(())
    }

    /// A float to an integer in a general register, cut off (2Ch) or rounded.
    fn cvt2si(&mut self, f: &Form) -> R<()> {
        let cut = f.op == 0x2c;
        let (bits, x) = if f.pp == 2 { (32, self.second32()?) } else { (64, self.second64()?) };
        if f.w {
            self.c.reg[self.reg] = to_int(bits, x, 64, cut);
        } else {
            self.sr(self.reg, 32, to_int(bits, x, 32, cut));
        }
        Ok(())
    }

    /// UCOMISS, UCOMISD and COMISS, COMISD.
    fn comi(&mut self, f: &Form) -> R<()> {
        let x = self.c.xmm[self.reg * 2];
        let (bits, x, y) = if f.pp == 0 { (32, x & LOW32, self.second32()?) } else { (64, x, self.second64()?) };
        // ZF, PF and CF as they lie in RFLAGS; the other three of the six cleared.
        let flags = raised(super::soft::comi(bits, f.op == 0x2e, x, y, mxcsr()));
        self.c.rflags = self.c.rflags & !ARITH | flags;
        Ok(())
    }

    /// MOVMSKPS, MOVMSKPD: the signs.
    fn movmsk(&mut self, f: &Form) -> R<()> {
        if self.md != 3 {
            return Err(Stop::Undefined);
        }
        let mut signs = 0;
        for k in 0..f.lanes {
            let [lo, hi] = self.lane(self.rm, k);
            signs |= if f.pp == 1 { (lo >> 63 | hi >> 63 << 1) << (2 * k) } else { (lo >> 31 & 1 | lo >> 63 << 1 | (hi >> 31 & 1) << 2 | hi >> 63 << 3) << (4 * k) };
        }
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
        if f.lanes == 2 {
            // At 256 bits: four singles of 128 bits to four doubles; four doubles
            // of 256 bits to four singles, which fill an XMM register.
            if f.pp == 0 {
                let s = self.second(0)?;
                self.put(f, self.reg, [[cvt_sd(s[0]), cvt_sd(s[0] >> 32)], [cvt_sd(s[1]), cvt_sd(s[1] >> 32)]]);
            } else {
                let s = self.whole_second(f)?;
                self.put128(f, self.reg, [cvt_ds(s[0][0]) | cvt_ds(s[0][1]) << 32, cvt_ds(s[1][0]) | cvt_ds(s[1][1]) << 32]);
            }
            return Ok(());
        }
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
                    to_int(32, lo, 32, f.pp == 2) | to_int(32, hi, 32, f.pp == 2) << 32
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
            return Err(Stop::Undefined);
        }
        self.wr(self.ea, Self::gw(f), self.c.reg[self.reg])
    }

    /// Two integers to doubles, and two doubles to integers.
    fn cvt_dq_pd(&mut self, f: &Form) -> R<()> {
        if f.lanes == 2 {
            // At 256 bits: four integers of 128 bits to four doubles; four doubles
            // of 256 bits to four integers, which fill an XMM register.
            if f.pp == 2 {
                let s = self.second(0)?;
                self.put(f, self.reg, [[i32_double(s[0]), i32_double(s[0] >> 32)], [i32_double(s[1]), i32_double(s[1] >> 32)]]);
            } else {
                let s = self.whole_second(f)?;
                let one = |_: &Self, d: u64| to_int(64, d, 32, f.pp == 1);
                self.put128(f, self.reg, [one(self, s[0][0]) | one(self, s[0][1]) << 32, one(self, s[1][0]) | one(self, s[1][1]) << 32]);
            }
            return Ok(());
        }
        let v = if f.pp == 2 {
            let s = self.second64()?;
            [i32_double(s), i32_double(s >> 32)]
        } else {
            let [s0, s1] = self.second(0)?;
            [to_int(64, s0, 32, f.pp == 1) | to_int(64, s1, 32, f.pp == 1) << 32, 0]
        };
        self.put128(f, self.reg, v);
        Ok(())
    }

    /// CMPPS and the others: all ones where the predicate holds.
    fn cmp(&mut self, f: &Form) -> R<()> {
        let single = |pred: u64, a: u64, b: u64| if holds(32, pred, a & LOW32, b & LOW32) { LOW32 } else { 0 };
        let double = |pred: u64, a: u64, b: u64| if holds(64, pred, a, b) { !0 } else { 0 };
        match f.pp {
            2 => {
                let (x, y) = (self.first(f, self.reg, 0), self.second32()?);
                let pred = self.fb()? & if f.vex { 31 } else { 7 };
                self.put128(f, self.reg, [x[0] & !LOW32 | single(pred, x[0], y), x[1]]);
            }
            3 => {
                let (x, y) = (self.first(f, self.reg, 0), self.second64()?);
                let pred = self.fb()? & if f.vex { 31 } else { 7 };
                self.put128(f, self.reg, [double(pred, x[0], y), x[1]]);
            }
            pp => {
                let y = self.whole_second(f)?;
                let pred = self.fb()? & if f.vex { 31 } else { 7 };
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
            // SHUFPD's byte has two bits for each lane; SHUFPS's eight are every
            // lane's.
            let two = imm >> (2 * k);
            v[k] = if f.pp == 1 { [x[(two & 1) as usize], y[k][(two >> 1 & 1) as usize]] } else { pick4(x, y[k], imm) };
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
            return Err(Stop::Undefined);
        }
        let imm = self.fb()?;
        let x = self.c.xmm[self.rm * 2 + (imm >> 2 & 1) as usize];
        self.sr(self.reg, 32, x >> ((imm & 3) * 16) & 0xffff);
        Ok(())
    }

    /// PMOVMSKB: the bytes' top bits.
    fn pmovmskb(&mut self, f: &Form) -> R<()> {
        if self.md != 3 {
            return Err(Stop::Undefined);
        }
        let mut bits = 0;
        for k in 0..f.lanes {
            let [lo, hi] = self.lane(self.rm, k);
            for i in 0..8 {
                bits |= ((lo >> (i * 8 + 7) & 1) << i | (hi >> (i * 8 + 7) & 1) << (i + 8)) << (16 * k);
            }
        }
        self.sr(self.reg, 32, bits);
        Ok(())
    }

    /// MASKMOVDQU: the bytes of the register whose byte in the mask has its top bit
    /// set go to memory at RDI.
    fn maskmov(&mut self, _: &Form) -> R<()> {
        if self.md != 3 {
            return Err(Stop::Undefined);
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
            return Err(Stop::Undefined);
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
        // The shifts by a count take it from the second source's low 128 bits, of
        // whatever length the rest is (AVX2, R235): in memory it is 16 bytes.
        if f.lanes == 2 && matches!(op, 0xd1..=0xd3 | 0xe1 | 0xe2 | 0xf1..=0xf3) {
            let count = self.second(0)?;
            let v = [pint(op, self.first(f, self.reg, 0), count).unwrap_or([0; 2]), pint(op, self.first(f, self.reg, 1), count).unwrap_or([0; 2])];
            self.put(f, self.reg, v);
            return Ok(());
        }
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

    // ---- SSE4.1 (R105) ----------------------------------------------------------------

    /// PBLENDVB, BLENDVPS, BLENDVPD: each byte, single or double of the result is the
    /// second source's where XMM0's has its top bit set, else the first source's.
    fn blendv(&mut self, f: &Form) -> R<()> {
        let w = match f.op {
            0x10 => 8,
            0x14 => 32,
            _ => 64,
        };
        let mut v = [[0; 2]; 2];
        for k in 0..f.lanes {
            let (a, b, by) = (self.first(f, self.reg, k), self.second(k)?, self.lane(0, k));
            let (a, b, by) = (elements(a, w), elements(b, w), elements(by, w));
            let picked: Vec<i64> = (0..a.len()).map(|i| if by[i] < 0 { b[i] } else { a[i] }).collect();
            v[k] = lane_from(&picked, w);
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// PTEST: ZF if the two have no bit in common, CF if the second has none that the
    /// first lacks; the other four flags cleared.
    fn ptest(&mut self, f: &Form) -> R<()> {
        let (mut common, mut lacking) = (0, 0);
        for k in 0..f.lanes {
            let (a, b) = (self.lane(self.reg, k), self.second(k)?);
            common |= a[0] & b[0] | a[1] & b[1];
            lacking |= !a[0] & b[0] | !a[1] & b[1];
        }
        self.c.rflags &= !ARITH;
        if common == 0 {
            self.c.rflags |= ZF;
        }
        if lacking == 0 {
            self.c.rflags |= CF;
        }
        Ok(())
    }

    /// The twelve PMOVSX and PMOVZX: the second source's lowest elements, each made
    /// wider with its sign or with zeros, as many as fill the result.
    fn pmovx(&mut self, f: &Form) -> R<()> {
        let (from, to) = match f.op & 7 {
            0 => (8, 16),
            1 => (8, 32),
            2 => (8, 64),
            3 => (16, 32),
            4 => (16, 64),
            _ => (32, 64),
        };
        let signed = f.op < 0x30;
        let widen = |source: u64, count: u32| -> Vec<i64> {
            (0..count)
                .map(|i| {
                    let e = source >> (i * from) & (!0 >> (64 - from));
                    if signed { sxl(e, from) } else { e as i64 }
                })
                .collect()
        };
        let count = 128 / to;
        if f.lanes == 2 {
            // To 256 bits (AVX2, R235): twice as many elements, from as much of
            // the second source's low 128 bits as they take.
            let bits = 2 * count * from;
            let source = match (self.md == 3, bits) {
                (true, _) => self.lane(self.rm, 0),
                (false, 128) => [self.rd(self.ea, 64)?, self.rd(self.ea + 8, 64)?],
                (false, _) => [self.rd(self.ea, bits)?, 0],
            };
            let all: Vec<i64> = if bits == 128 { [widen(source[0], count), widen(source[1], count)].concat() } else { widen(source[0], 2 * count) };
            let half = count as usize;
            self.put(f, self.reg, [lane_from(&all[..half], to), lane_from(&all[half..], to)]);
            return Ok(());
        }
        let source = if self.md == 3 { self.c.xmm[self.rm * 2] } else { self.rd(self.ea, count * from)? };
        self.put128(f, self.reg, lane_from(&widen(source, count), to));
        Ok(())
    }

    /// MOVSLDUP and MOVSHDUP: the second source's even singles, or its odd ones,
    /// each twice. MOVDDUP: its low double twice.
    fn movdup(&mut self, f: &Form) -> R<()> {
        if f.pp == 3 && f.lanes == 1 {
            let low = self.second64()?;
            self.put128(f, self.reg, [low, low]);
            return Ok(());
        }
        if f.pp == 3 {
            // At 256 bits: each lane's low double twice.
            let v = self.whole_second(f)?.map(|lane| [lane[0], lane[0]]);
            self.put(f, self.reg, v);
            return Ok(());
        }
        let mut v = self.whole_second(f)?;
        for lane in v.iter_mut().take(f.lanes) {
            for word in lane.iter_mut() {
                let single = if f.op == 0x12 { *word & LOW32 } else { *word >> 32 };
                *word = single | single << 32;
            }
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// ADDSUBPS and ADDSUBPD, HADDPS, HADDPD, HSUBPS, HSUBPD (`sse3_lane`).
    fn sse3(&mut self, f: &Form) -> R<()> {
        let (op, double) = (f.op, f.pp == 1);
        self.lanewise(f, |a, b| sse3_lane(op, double, a, b))
    }

    /// MOVNTDQA and LDDQU: from memory only.
    fn movntdqa(&mut self, f: &Form) -> R<()> {
        if self.md == 3 {
            return Err(Stop::Undefined);
        }
        let v = self.whole_second(f)?;
        self.put(f, self.reg, v);
        Ok(())
    }

    /// The packed integers of SSE4.1 that take a lane of each source to a lane.
    fn sse41(&mut self, f: &Form) -> R<()> {
        let op = f.op;
        self.lanewise(f, |a, b| match op {
            // PMULDQ: the low doubles of each quad, with their signs, multiplied.
            0x28 => [(sxl(a[0], 32) * sxl(b[0], 32)) as u64, (sxl(a[1], 32) * sxl(b[1], 32)) as u64],
            // PCMPGTQ: with their signs.
            0x37 => [if (a[0] as i64) > b[0] as i64 { !0 } else { 0 }, if (a[1] as i64) > b[1] as i64 { !0 } else { 0 }],
            // PCMPEQQ.
            0x29 => [if a[0] == b[0] { !0 } else { 0 }, if a[1] == b[1] { !0 } else { 0 }],
            // PACKUSDW: doubles with their signs to words without, kept in range.
            0x2b => [pack(a[0], 32, true) | pack(a[1], 32, true) << 32, pack(b[0], 32, true) | pack(b[1], 32, true) << 32],
            // PMULLD: the product's low half.
            0x40 => {
                let low: Vec<i64> = elements(a, 32).into_iter().zip(elements(b, 32)).map(|(x, y)| x.wrapping_mul(y)).collect();
                lane_from(&low, 32)
            }
            // PHMINPOSUW: the second source's smallest word and, above it, which
            // word it is (the lowest of equals); the rest zero.
            0x41 => {
                let words: Vec<u64> = elements(b, 16).into_iter().map(|w| w as u64 & 0xffff).collect();
                let at = (0..8).min_by_key(|&i| (words[i], i)).unwrap();
                [words[at] | (at as u64) << 16, 0]
            }
            // The smaller and the larger: bytes and doubles with their signs, words
            // and doubles without.
            _ => {
                let (w, signed, larger) = match op {
                    0x38 => (8, true, false),
                    0x39 => (32, true, false),
                    0x3a => (16, false, false),
                    0x3b => (32, false, false),
                    0x3c => (8, true, true),
                    0x3d => (32, true, true),
                    0x3e => (16, false, true),
                    _ => (32, false, true),
                };
                let as_is = |e: i64| if signed { e } else { e & ((1 << w) - 1) };
                let chosen: Vec<i64> = elements(a, w).into_iter().zip(elements(b, w)).map(|(x, y)| if larger { as_is(x).max(as_is(y)) } else { as_is(x).min(as_is(y)) }).collect();
                lane_from(&chosen, w)
            }
        })
    }

    /// ROUNDPS, ROUNDPD, ROUNDSS, ROUNDSD. What is not a number comes out quiet.
    fn round(&mut self, f: &Form) -> R<()> {
        // The whole of the second operand for the packed two; a single or a double
        // of it for the scalar two, which read no more of memory than that.
        let (b, low) = match f.op {
            0x08 | 0x09 => (self.whole_second(f)?, 0),
            0x0a => ([[0; 2]; 2], self.second32()?),
            _ => ([[0; 2]; 2], self.second64()?),
        };
        let byte = self.fb()?;
        let single = |_: &Self, x: u64| raised(super::soft::round(32, x & LOW32, byte as u32, mxcsr()));
        let double = |_: &Self, x: u64| raised(super::soft::round(64, x, byte as u32, mxcsr()));
        match f.op {
            0x08 | 0x09 => {
                let mut v = [[0; 2]; 2];
                for k in 0..f.lanes {
                    for w in 0..2 {
                        v[k][w] = if f.op == 0x08 { single(self, b[k][w]) | single(self, b[k][w] >> 32) << 32 } else { double(self, b[k][w]) };
                    }
                }
                self.put(f, self.reg, v);
            }
            0x0a => {
                let a = self.first(f, self.reg, 0);
                self.put128(f, self.reg, [a[0] & !LOW32 | single(self, low), a[1]]);
            }
            _ => {
                let a = self.first(f, self.reg, 0);
                self.put128(f, self.reg, [double(self, low), a[1]]);
            }
        }
        Ok(())
    }

    /// BLENDPS, BLENDPD, PBLENDW: each single, double or word of the result is the
    /// second source's where the byte has that element's bit set.
    fn blend(&mut self, f: &Form) -> R<()> {
        let w = match f.op {
            0x0c | 0x02 => 32,
            0x0d => 64,
            _ => 16,
        };
        let b = self.whole_second(f)?;
        let byte = self.fb()?;
        let mut v = [[0; 2]; 2];
        for k in 0..f.lanes {
            let (x, y) = (elements(self.first(f, self.reg, k), w), elements(b[k], w));
            // The byte's bits go on from one lane's elements to the next's; of words
            // (AVX2, R235) there are eight to a lane, and the byte is used again.
            let picked: Vec<i64> = (0..x.len()).map(|i| if byte >> ((k * x.len() + i) % 8) & 1 != 0 { y[i] } else { x[i] }).collect();
            v[k] = lane_from(&picked, w);
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// PEXTRB, PEXTRW, PEXTRD, PEXTRQ, EXTRACTPS: the element the byte names, to a
    /// general register (the rest of it zero) or to memory of the element's size.
    fn pextr(&mut self, f: &Form) -> R<()> {
        let byte = self.fb()?;
        let w = match f.op {
            0x14 => 8,
            0x15 => 16,
            0x16 if f.w => 64,
            _ => 32,
        };
        let x = self.lane(self.reg, 0);
        let whole = (x[1] as u128) << 64 | x[0] as u128;
        let e = (whole >> ((byte as u32 % (128 / w)) * w)) as u64 & (!0 >> (64 - w));
        if self.md == 3 {
            self.c.reg[self.rm] = e;
            return Ok(());
        }
        self.wr(self.ea, w, e)
    }

    /// PINSRB, PINSRD, PINSRQ: a general register's low bits, or memory, into the
    /// element the byte names.
    fn pinsr(&mut self, f: &Form) -> R<()> {
        let w = match f.op {
            0x20 => 8,
            _ if f.w => 64,
            _ => 32,
        };
        let e = if self.md == 3 { self.c.reg[self.rm] & (!0 >> (64 - w)) } else { self.rd(self.ea, w)? };
        let byte = self.fb()?;
        let x = self.first(f, self.reg, 0);
        let at = (byte as u32 % (128 / w)) * w;
        let whole = ((x[1] as u128) << 64 | x[0] as u128) & !((!0u128 >> (128 - w)) << at) | (e as u128) << at;
        self.put128(f, self.reg, [whole as u64, (whole >> 64) as u64]);
        Ok(())
    }

    /// INSERTPS: one single of the second source (the one the byte's top two bits
    /// name, of a register; the only one, of memory) into the first's place named
    /// by the next two; then each single zeroed whose bit of the low four is set.
    fn insertps(&mut self, f: &Form) -> R<()> {
        let source = if self.md == 3 { Some(self.lane(self.rm, 0)) } else { None };
        let from_memory = if source.is_none() { self.rd(self.ea, 32)? } else { 0 };
        let byte = self.fb()?;
        let single = match source {
            Some(s) => elements(s, 32)[(byte >> 6 & 3) as usize] as u64 & LOW32,
            None => from_memory,
        };
        let mut singles = elements(self.first(f, self.reg, 0), 32);
        singles[(byte >> 4 & 3) as usize] = single as i64;
        for (i, s) in singles.iter_mut().enumerate() {
            if byte >> i & 1 != 0 {
                *s = 0;
            }
        }
        self.put128(f, self.reg, lane_from(&singles, 32));
        Ok(())
    }

    /// DPPS and DPPD (`dpps`, `dppd`).
    fn dot(&mut self, f: &Form) -> R<()> {
        let b = self.whole_second(f)?;
        let byte = self.fb()?;
        let mut v = [[0; 2]; 2];
        for k in 0..f.lanes {
            let a = self.first(f, self.reg, k);
            v[k] = if f.op == 0x40 { dpps(a, b[k], byte) } else { dppd(a, b[k], byte) };
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// PCMPESTRM, PCMPESTRI, PCMPISTRM, PCMPISTRI: the comparison is
    /// `strings::compare`; the two with E are given the strings' lengths in RAX and
    /// RDX, the two with I find them by a zero; the answer is an index in RCX (its
    /// upper half cleared) or a mask in XMM0.
    fn pcmpstr(&mut self, f: &Form) -> R<()> {
        let whole = |x: Lane| (x[1] as u128) << 64 | x[0] as u128;
        let (first, second) = (whole(self.lane(self.reg, 0)), whole(self.second(0)?));
        let byte = self.fb()? as u8;
        let lengths = (f.op < 0x62).then_some((self.c.reg[RAX], self.c.reg[RDX], f.w));
        let compared = super::strings::compare(first, second, lengths, byte);
        self.c.rflags = self.c.rflags & !ARITH | compared.flags;
        if f.op & 1 != 0 {
            self.c.reg[RCX] = compared.index(byte) as u64;
        } else {
            let mask = compared.mask(byte);
            self.put128(f, 0, [mask as u64, (mask >> 64) as u64]);
        }
        Ok(())
    }

    /// FMA (R234): the opcode's high half says which operand is which (`soft::fused`),
    /// its low half what is done: 6 and 7 add in the odd elements and subtract in
    /// the even ones, or the other way; 8 and 9 add; Ah and Bh subtract; Ch to Fh
    /// the same two with the product's sign turned. The odd ones from 9 are of one
    /// number: the rest of the first operand's low lane stays.
    fn fma(&mut self, f: &Form) -> R<()> {
        let (form, kind) = ((f.op >> 4) as u32 - 9, f.op & 15);
        let bits = if f.w { 64 } else { 32 };
        let minus_product = kind >= 0xc;
        let one = move |element: usize, o: [u64; 3]| {
            let minus_addend = match kind {
                6 => element % 2 == 0,
                7 => element % 2 == 1,
                _ => kind & 2 != 0,
            };
            raised(super::soft::fused(bits, form, minus_product, minus_addend, o, mxcsr()))
        };
        let second = f.v.unwrap_or(self.reg);
        if kind >= 9 && kind % 2 == 1 {
            let (a, b) = (self.lane(self.reg, 0), self.lane(second, 0));
            let c = if f.w { self.second64()? } else { self.second32()? };
            let low = if f.w { one(1, [a[0], b[0], c]) } else { a[0] & !LOW32 | one(1, [a[0] & LOW32, b[0] & LOW32, c]) };
            self.put128(f, self.reg, [low, a[1]]);
            return Ok(());
        }
        let mut v = [[0; 2]; 2];
        for (k, lane) in v.iter_mut().enumerate().take(f.lanes) {
            let (a, b, c) = (self.lane(self.reg, k), self.lane(second, k), self.second(k)?);
            for (i, word) in lane.iter_mut().enumerate() {
                *word = if f.w {
                    one(i, [a[i], b[i], c[i]])
                } else {
                    let half = |n: usize| one(2 * i + n, [a[i] >> (32 * n) & LOW32, b[i] >> (32 * n) & LOW32, c[i] >> (32 * n) & LOW32]);
                    half(0) | half(1) << 32
                };
            }
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// MOVBE (R233): a word of 16, 32 or 64 bits between a register and memory, its
    /// bytes in the other order. Between two registers there is no instruction.
    fn movbe(&mut self, f: &Form) -> R<()> {
        if self.md == 3 {
            return Err(Stop::Undefined);
        }
        // Behind 66h with REX.W it is no instruction: so the machine asked as a
        // Haswell has it (R238; a Cascade Lake under it. A Granite Rapids runs it,
        // of 64 bits).
        if f.pp == 1 && f.w {
            return Err(Stop::Undefined);
        }
        let w = match f.pp {
            1 => 16,
            _ if f.w => 64,
            _ => 32,
        };
        let turned = |v: u64| v.swap_bytes() >> (64 - w);
        if f.op == 0xf0 {
            let v = self.rd(self.ea, w)?;
            self.sr(self.reg, w, turned(v));
            Ok(())
        } else {
            self.wr(self.ea, w, turned(self.gr(self.reg, w)))
        }
    }

    /// BMI1's and BMI2's instructions of three general operands (R233): the
    /// register in ModRM's register field is written; `v` is the one VEX.vvvv
    /// names, `e` the register or memory of r/m.
    ///
    /// The flags the manual leaves undefined are as the rented Granite Rapids
    /// leaves them (R233).
    fn bmi(&mut self, f: &Form) -> R<()> {
        let w = Self::gw(f);
        let e = self.rm_get(w)?;
        let v = f.v.map_or(0, |v| self.gr(v, w));
        let top = super::msb(w);
        let all = super::mask(w);
        let kept = self.c.rflags & !super::ARITH;
        let (sign, zero) = (|r: u64| if r & top != 0 { super::SF } else { 0 }, |r: u64| if r & all == 0 { super::ZF } else { 0 });
        match (f.op, f.pp) {
            // ANDN: the second source and not the first.
            (0xf2, _) => {
                let r = !v & e;
                self.sr(self.reg, w, r);
                self.c.rflags = kept | sign(r) | zero(r);
            }
            // BZHI: the bits from the index up are zeroed; an index past the operand
            // leaves it whole and sets CF.
            (0xf5, 0) => {
                let n = v & 0xff;
                let r = if n < w as u64 { e & ((1u64 << n) - 1) } else { e };
                self.sr(self.reg, w, r);
                self.c.rflags = kept | sign(r) | zero(r) | if n >= w as u64 { super::CF } else { 0 };
            }
            // PEXT: the source's bits where the mask has ones, gathered at the bottom.
            (0xf5, 2) => {
                let (mut r, mut k) = (0u64, 0);
                for i in 0..w {
                    if e >> i & 1 != 0 {
                        r |= (v >> i & 1) << k;
                        k += 1;
                    }
                }
                self.sr(self.reg, w, r);
            }
            // PDEP: the source's low bits, spread to where the mask has ones.
            (0xf5, _) => {
                let (mut r, mut k) = (0u64, 0);
                for i in 0..w {
                    if e >> i & 1 != 0 {
                        r |= (v >> k & 1) << i;
                        k += 1;
                    }
                }
                self.sr(self.reg, w, r);
            }
            // MULX: RDX times the operand, the low half to the register in vvvv and
            // then the high half to the one in ModRM, which stays if they are one.
            (0xf6, _) => {
                let product = (self.gr(2, w) as u128) * (e as u128);
                if let Some(low) = f.v {
                    self.sr(low, w, product as u64 & all);
                }
                self.sr(self.reg, w, (product >> w) as u64 & all);
            }
            // BEXTR: from the bit the control's low byte names, as many bits as its
            // second byte says.
            (0xf7, 0) => {
                let (start, len) = (v & 0xff, v >> 8 & 0xff);
                let shifted = if start < w as u64 { e >> start } else { 0 };
                let r = if len < w as u64 { shifted & ((1u64 << len) - 1) } else { shifted };
                self.sr(self.reg, w, r);
                self.c.rflags = kept | zero(r);
            }
            // SHLX, SARX, SHRX: by the count in vvvv's register, cut to the operand's
            // size; no flag is written.
            (0xf7, pp) => {
                let n = (v & (w as u64 - 1)) as u32;
                let r = match pp {
                    1 => e << n,
                    2 => (super::sx(e, w) as i64 >> n) as u64,
                    _ => e >> n,
                };
                self.sr(self.reg, w, r);
            }
            // RORX: turned right by the byte's count; no flag is written.
            _ => {
                let n = (self.fb()? & (w as u64 - 1)) as u32;
                let r = if n == 0 { e } else { e >> n | e << (w - n) };
                self.sr(self.reg, w, r);
            }
        }
        Ok(())
    }

    /// BLSR, BLSMSK, BLSI (R233), chosen by ModRM's middle field: the lowest set
    /// bit cleared; a mask up to it; that bit alone. The result goes to the
    /// register VEX.vvvv names.
    fn bls(&mut self, f: &Form) -> R<()> {
        let w = Self::gw(f);
        let kind = self.reg & 7;
        if !(1..=3).contains(&kind) {
            return Err(Stop::Undefined);
        }
        let e = self.rm_get(w)?;
        let all = super::mask(w);
        let r = match kind {
            1 => e & e.wrapping_sub(1),
            2 => e ^ e.wrapping_sub(1),
            _ => e & e.wrapping_neg(),
        } & all;
        if let Some(to) = f.v {
            self.sr(to, w, r);
        }
        let carry = if kind == 3 { e != 0 } else { e == 0 };
        let mut flags = self.c.rflags & !super::ARITH;
        flags |= if carry { super::CF } else { 0 } | if r == 0 { super::ZF } else { 0 } | if r & super::msb(w) != 0 { super::SF } else { 0 };
        self.c.rflags = flags;
        Ok(())
    }

    /// CRC32: the sum (CRC-32C, the polynomial 11EDC6F41h) in the register's low
    /// half, gone on over the bytes of the second operand, the lowest first. The
    /// register's upper half is cleared.
    fn crc32(&mut self, f: &Form) -> R<()> {
        let w = match f.op {
            0xf0 => 8,
            _ if f.w => 64,
            _ if self.p66 => 16,
            _ => 32,
        };
        let v = self.rm_get(w)?;
        let mut sum = self.c.reg[self.reg] as u32;
        for i in 0..w / 8 {
            sum ^= (v >> (8 * i)) as u8 as u32;
            for _ in 0..8 {
                sum = sum >> 1 ^ (0x82f6_3b78 & 0u32.wrapping_sub(sum & 1));
            }
        }
        self.c.reg[self.reg] = sum as u64;
        Ok(())
    }

    /// AESENC, AESENCLAST, AESDEC, AESDECLAST: a round on the first source with the
    /// second as its key. AESIMC: the second source's columns mixed back.
    fn aes(&mut self, f: &Form) -> R<()> {
        use super::aes;
        let op = f.op;
        self.lanewise(f, |a, b| {
            let (state, key) = (bytes_of(a), bytes_of(b));
            lane_of(match op {
                0xdb => aes::mix_back(key),
                0xdc => aes::encrypt(state, key, false),
                0xdd => aes::encrypt(state, key, true),
                0xde => aes::decrypt(state, key, false),
                _ => aes::decrypt(state, key, true),
            })
        })
    }

    /// AESKEYGENASSIST: from the second source and the byte alone.
    fn aeskeygenassist(&mut self, f: &Form) -> R<()> {
        let source = self.second(0)?;
        let constant = self.fb()? as u8;
        self.put128(f, self.reg, lane_of(super::aes::key_assist(bytes_of(source), constant)));
        Ok(())
    }

    /// PCLMULQDQ: one half of the first source (the high one if the byte's bit 0 is
    /// set) times one half of the second (bit 4), without carries.
    fn pclmulqdq(&mut self, f: &Form) -> R<()> {
        let b = self.whole_second(f)?;
        let byte = self.fb()?;
        let mut v = [[0; 2]; 2];
        for k in 0..f.lanes {
            let a = self.first(f, self.reg, k);
            let product = super::aes::carryless(a[(byte & 1) as usize], b[k][(byte >> 4 & 1) as usize]);
            v[k] = [product as u64, (product >> 64) as u64];
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    // ---- MMX (R118) --------------------------------------------------------------------

    /// The MMX register or the 64 bits of memory that r/m names.
    fn mm_second(&self) -> R<u64> {
        if self.md == 3 { Ok(self.c.x87.mmx(self.rm & 7)) } else { self.rd(self.ea, 64) }
    }

    /// Writes MMX register `i`, the x87 made as an MMX instruction leaves it.
    fn mm_put(&mut self, i: usize, v: u64) {
        self.c.x87.mmx_touched();
        self.c.x87.set_mmx(i & 7, v);
    }

    /// The instructions of MMX registers behind 0Fh.
    fn mmx(&mut self, f: &Form) -> R<()> {
        let (reg, rm) = (self.reg & 7, self.rm & 7);
        let gw = Self::gw(f);
        match (f.op, f.pp) {
            // MOVQ to the register, and from it; MOVNTQ, to memory only.
            (0x6f, _) => {
                let v = self.mm_second()?;
                self.mm_put(reg, v);
            }
            (0x7f | 0xe7, _) => {
                let v = self.c.x87.mmx(reg);
                if self.md == 3 {
                    if f.op == 0xe7 {
                        return Err(Stop::Undefined);
                    }
                    self.mm_put(rm, v);
                } else {
                    self.wr(self.ea, 64, v)?;
                    self.c.x87.mmx_touched();
                }
            }
            // MOVD and MOVQ with a general register or memory.
            (0x6e, _) => {
                let v = self.rm_get(gw)?;
                self.mm_put(reg, v);
            }
            (0x7e, _) => {
                self.rm_set(gw, self.c.x87.mmx(reg))?;
                self.c.x87.mmx_touched();
            }
            // MOVQ2DQ and MOVDQ2Q, between registers only.
            (0xd6, 2) => {
                if self.md != 3 {
                    return Err(Stop::Undefined);
                }
                let v = self.c.x87.mmx(rm);
                self.c.x87.mmx_touched();
                self.put128(f, self.reg, [v, 0]);
            }
            (0xd6, _) => {
                if self.md != 3 {
                    return Err(Stop::Undefined);
                }
                let v = self.c.xmm[self.rm * 2];
                self.mm_put(reg, v);
            }
            (0x70, _) => {
                let s = self.mm_second()?;
                let byte = self.fb()?;
                self.mm_put(reg, shuf4(s, byte));
            }
            // The shifts by a constant: /2 right, /4 right keeping the sign, /6 left.
            (0x71..=0x73, _) => {
                if self.md != 3 {
                    return Err(Stop::Undefined);
                }
                let n = self.fb()?;
                let kind = match self.reg & 7 {
                    2 => 0,
                    4 if f.op != 0x73 => 1,
                    6 => 2,
                    _ => return Err(Stop::Undefined),
                };
                let v = pshift(kind, 16 << (f.op - 0x71), self.c.x87.mmx(rm), n);
                self.mm_put(rm, v);
            }
            (0xc4, _) => {
                let v = self.rm_get(16)?;
                let at = (self.fb()? & 3) * 16;
                let x = self.c.x87.mmx(reg);
                self.mm_put(reg, x & !(0xffff << at) | v << at);
            }
            (0xc5, _) => {
                if self.md != 3 {
                    return Err(Stop::Undefined);
                }
                let at = (self.fb()? & 3) * 16;
                let x = self.c.x87.mmx(rm);
                self.c.x87.mmx_touched();
                self.sr(self.reg, 32, x >> at & 0xffff);
            }
            (0xd7, _) => {
                if self.md != 3 {
                    return Err(Stop::Undefined);
                }
                let x = self.c.x87.mmx(rm);
                self.c.x87.mmx_touched();
                self.sr(self.reg, 32, (0..8).fold(0, |bits, i| bits | (x >> (i * 8 + 7) & 1) << i));
            }
            // MASKMOVQ: the bytes whose byte in the mask has its top bit set, to
            // memory at RDI.
            (0xf7, _) => {
                if self.md != 3 {
                    return Err(Stop::Undefined);
                }
                let am = if self.asz32 { LOW32 } else { !0 };
                let at = (self.c.reg[RDI] & am).wrapping_add(self.seg_base());
                let (bytes, mask) = (self.c.x87.mmx(reg), self.c.x87.mmx(rm));
                for i in 0..8u64 {
                    if mask >> (i * 8 + 7) & 1 != 0 {
                        self.wr(at.wrapping_add(i), 8, bytes >> (i * 8) & 0xff)?;
                    }
                }
                self.c.x87.mmx_touched();
            }
            // The packed integers of two operands, on 64 bits.
            (op, _) => {
                let (a, b) = (self.c.x87.mmx(reg), self.mm_second()?);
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
                let v = match op {
                    _ if by_count.is_some() => {
                        let (kind, w) = by_count.unwrap();
                        pshift(kind, w, a, b)
                    }
                    // The unpacks: the low halves' elements in turn, or the high ones'.
                    0x60..=0x62 => weave(a, b, 8 << (op - 0x60)).0,
                    0x68..=0x6a => weave(a, b, 8 << (op - 0x68)).1,
                    0x63 | 0x67 | 0x6b => {
                        let w = if op == 0x6b { 32 } else { 16 };
                        pack(a, w, op == 0x67) | pack(b, w, op == 0x67) << 32
                    }
                    _ => pop64(op, a, b).ok_or(Stop::Undefined)?,
                };
                self.mm_put(reg, v);
            }
        }
        Ok(())
    }

    /// The conversions between two whole numbers of 32 bits in an MMX register or
    /// memory and two floats: CVTPI2PS, CVTPI2PD, and the four the other way. (From
    /// memory, the two to floats leave the x87 as it is.)
    fn mmx_floats(&mut self, f: &Form) -> R<()> {
        let reg = self.reg & 7;
        match f.op {
            0x2a => {
                let whole = self.mm_second()?;
                if self.md == 3 {
                    self.c.x87.mmx_touched();
                }
                let a = self.lane(self.reg, 0);
                let v = if f.pp == 0 { [i32_single(whole) | i32_single(whole >> 32) << 32, a[1]] } else { [i32_double(whole), i32_double(whole >> 32)] };
                self.put128(f, self.reg, v);
            }
            _ => {
                let cut = f.op == 0x2c;
                let v = if f.pp == 0 {
                    let s = self.second64()?;
                    to_int(32, s & LOW32, 32, cut) | to_int(32, s >> 32, 32, cut) << 32
                } else {
                    let s = self.second(0)?;
                    to_int(64, s[0], 32, cut) | to_int(64, s[1], 32, cut) << 32
                };
                self.mm_put(reg, v);
            }
        }
        Ok(())
    }

    /// SSSE3's instructions of MMX registers, and PALIGNR (behind 0F 3A).
    fn mmx38(&mut self, f: &Form) -> R<()> {
        let reg = self.reg & 7;
        let (a, b) = (self.c.x87.mmx(reg), self.mm_second()?);
        // The elements of 64 bits, each with its sign; and 64 bits of such elements.
        let of = |x: u64, w: u32| elements([x, 0], w)[..(64 / w) as usize].to_vec();
        let made = |e: &[i64], w: u32| lane_from(e, w)[0];
        if f.op == 0x0f {
            // (Behind 0F 3A: the only row of MMX registers there.)
            let count = self.fb()? as u32;
            let both = (a as u128) << 64 | b as u128;
            self.mm_put(reg, if count >= 16 { 0 } else { (both >> (8 * count)) as u64 });
            return Ok(());
        }
        let v = match f.op {
            0x00 => u64::from_le_bytes(std::array::from_fn(|i| {
                let by = b.to_le_bytes()[i];
                if by & 0x80 != 0 { 0 } else { a.to_le_bytes()[(by & 7) as usize] }
            })),
            0x01 | 0x02 | 0x03 | 0x05 | 0x06 | 0x07 => {
                let (w, sub, kept) = match f.op {
                    0x01 => (16, false, false),
                    0x02 => (32, false, false),
                    0x03 => (16, false, true),
                    0x05 => (16, true, false),
                    0x06 => (32, true, false),
                    _ => (16, true, true),
                };
                let mut all = of(a, w);
                all.extend(of(b, w));
                let pairs: Vec<i64> = all
                    .chunks(2)
                    .map(|p| {
                        let r = if sub { p[0] - p[1] } else { p[0] + p[1] };
                        if kept { r.clamp(-0x8000, 0x7fff) } else { r }
                    })
                    .collect();
                made(&pairs, w)
            }
            0x04 => {
                let (x, y) = (a.to_le_bytes(), b.to_le_bytes());
                let words: Vec<i64> = (0..4).map(|i| (x[2 * i] as i64 * y[2 * i] as i8 as i64 + x[2 * i + 1] as i64 * y[2 * i + 1] as i8 as i64).clamp(-0x8000, 0x7fff)).collect();
                made(&words, 16)
            }
            0x08..=0x0a => {
                let w = 8 << (f.op - 0x08);
                made(&of(a, w).into_iter().zip(of(b, w)).map(|(x, y)| x * y.signum()).collect::<Vec<_>>(), w)
            }
            0x0b => made(&of(a, 16).into_iter().zip(of(b, 16)).map(|(x, y)| ((x * y >> 14) + 1) >> 1).collect::<Vec<_>>(), 16),
            _ => {
                let w = 8 << (f.op - 0x1c);
                made(&of(b, w).into_iter().map(i64::abs).collect::<Vec<_>>(), w)
            }
        };
        self.mm_put(reg, v);
        Ok(())
    }

    // ---- AVX's own (R112) --------------------------------------------------------------

    /// VZEROUPPER: every register's upper half zeroed. VZEROALL (the form of 256
    /// bits): every register.
    fn vzero(&mut self, f: &Form) -> R<()> {
        // Without VEX the opcode is EMMS: every x87 register empty.
        if !f.vex {
            self.c.x87.emms();
            self.c.in_use |= 1;
            return Ok(());
        }
        self.c.ymm = [0; 32];
        self.c.in_use &= !4;
        if f.lanes == 2 {
            self.c.xmm = [0; 32];
            self.c.in_use &= !2;
        }
        Ok(())
    }

    /// VPERMILPS and VPERMILPD: each element of the result is the one of the same
    /// lane of the source that two bits (for singles) or one (for doubles) name. By a
    /// register (0F 38 0C, 0D): the bits are in the second source's element at that
    /// place, its low two, or for doubles its bit 1; the source is the first. By a
    /// byte (0F 3A 04, 05): the source is the second operand; a single's two bits
    /// are the byte's for that place in every lane, a double's one bit goes on from
    /// lane to lane.
    fn permil(&mut self, f: &Form) -> R<()> {
        let b = self.whole_second(f)?;
        let mut v = [[0; 2]; 2];
        match f.op {
            0x0c | 0x0d => {
                for k in 0..f.lanes {
                    let a = self.first(f, self.reg, k);
                    v[k] = if f.op == 0x0c {
                        let (from, by) = (elements(a, 32), elements(b[k], 32));
                        lane_from(&by.iter().map(|c| from[(c & 3) as usize]).collect::<Vec<_>>(), 32)
                    } else {
                        [a[(b[k][0] >> 1 & 1) as usize], a[(b[k][1] >> 1 & 1) as usize]]
                    };
                }
            }
            _ => {
                let byte = self.fb()?;
                for k in 0..f.lanes {
                    v[k] = if f.op == 0x04 { pick4(b[k], b[k], byte) } else { [b[k][(byte >> (2 * k) & 1) as usize], b[k][(byte >> (2 * k + 1) & 1) as usize]] };
                }
            }
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// VTESTPS and VTESTPD: as PTEST, of the elements' sign bits alone.
    fn vtest(&mut self, f: &Form) -> R<()> {
        let signs = if f.op == 0x0e { 0x8000_0000_8000_0000 } else { 0x8000_0000_0000_0000u64 };
        let (mut common, mut lacking) = (0, 0);
        for k in 0..f.lanes {
            let (a, b) = (self.lane(self.reg, k), self.second(k)?);
            common |= (a[0] & b[0] | a[1] & b[1]) & signs;
            lacking |= (!a[0] & b[0] | !a[1] & b[1]) & signs;
        }
        self.c.rflags &= !ARITH;
        if common == 0 {
            self.c.rflags |= ZF;
        }
        if lacking == 0 {
            self.c.rflags |= CF;
        }
        Ok(())
    }

    /// VBROADCASTSS, VBROADCASTSD, VBROADCASTF128: a single, a double or 128 bits of
    /// memory in every place of the result. (From a register is AVX2's.)
    fn broadcast(&mut self, f: &Form) -> R<()> {
        if self.md == 3 {
            // From a register: AVX2's (R236), and of a single or a double only.
            if !super::haswell() || !matches!(f.op, 0x18 | 0x19) {
                return Err(Stop::Undefined);
            }
            let low = self.c.xmm[self.rm * 2];
            let lane = if f.op == 0x18 { [(low & LOW32) | (low & LOW32) << 32; 2] } else { [low; 2] };
            self.put(f, self.reg, [lane; 2]);
            return Ok(());
        }
        let lane = match f.op {
            0x18 => {
                let single = self.rd(self.ea, 32)?;
                [single | single << 32; 2]
            }
            0x19 => [self.rd(self.ea, 64)?; 2],
            _ => self.second(0)?,
        };
        self.put(f, self.reg, [lane; 2]);
        Ok(())
    }

    /// VMASKMOVPS and VMASKMOVPD: the elements whose sign bit is set in the first
    /// source are moved, from memory (the others zero) or to it (the others left).
    /// Memory under an element that is not moved is not touched.
    fn vmaskmov(&mut self, f: &Form) -> R<()> {
        if self.md == 3 {
            return Err(Stop::Undefined);
        }
        // (VPMASKMOVD and VPMASKMOVQ, R236: the same of integers, VEX.W for quads.)
        let (w, store) = match f.op {
            0x8c | 0x8e => (if f.w { 64u32 } else { 32 }, f.op == 0x8e),
            op => (if op & 1 == 0 { 32 } else { 64 }, op >= 0x2e),
        };
        let count = (128 / w) as usize;
        // A store that cannot be made writes nothing, and the address it is
        // refused for is not the first that cannot be written: on hal (R119, four
        // masks at the end of what is mapped) it is the first byte of the lowest
        // element that is to be written, if that cannot be; else the last byte of
        // the highest. (A load is refused for the first byte it cannot read.)
        if store {
            let step = w as u64 / 8;
            let wanted: Vec<u64> = (0..f.lanes)
                .flat_map(|k| elements(self.first(f, self.reg, k), w).into_iter().enumerate().map(move |(i, m)| (k, i, m)))
                .filter(|&(_, _, m)| m < 0)
                .map(|(k, i, _)| self.ea.wrapping_add(16 * k as u64 + i as u64 * step))
                .collect();
            if let (Some(&low), Some(&high)) = (wanted.first(), wanted.last()) {
                self.m.check(low, 1, crate::mem::Access::Write)?;
                self.m.check(high.wrapping_add(step - 1), 1, crate::mem::Access::Write)?;
            }
        }
        let mut v = [[0; 2]; 2];
        for k in 0..f.lanes {
            let mask = elements(self.first(f, self.reg, k), w);
            let from = elements(self.lane(self.reg, k), w);
            let mut read = vec![0i64; count];
            for i in 0..count {
                if mask[i] >= 0 {
                    continue;
                }
                let at = self.ea.wrapping_add((16 * k + i * (w as usize / 8)) as u64);
                if !store {
                    read[i] = self.rd(at, w)? as i64;
                } else {
                    self.wr(at, w, from[i] as u64)?;
                }
            }
            v[k] = lane_from(&read, w);
        }
        if !store {
            self.put(f, self.reg, v);
        }
        Ok(())
    }

    // ---- AVX2's own (R236) --------------------------------------------------------------

    /// The gathers (R237): VPGATHERDD, DQ, QD, QQ and VGATHERDPS, DPD, QPS, QPD. The
    /// memory is a base (and a displacement) with a vector register of indexes,
    /// each with its sign, times the scale; the opcode's low bit says indexes of 64
    /// bits, VEX.W elements of 64 bits, and there are as many elements as both
    /// vectors have. An element is read where its place in the mask register (in
    /// vvvv) has its top bit set, from the lowest up, and its place in the mask is
    /// cleared when it is done: so a fault leaves the elements before it read and
    /// their mask cleared. At the end the mask is zero and the destination is zero
    /// above its elements. (An element that is not wanted is not read, whatever its
    /// address.) Memory is to be named with SIB, and no two of the three
    /// registers are to be the same.
    fn gather(&mut self, f: &Form) -> R<()> {
        let b = self.fb()? as u8;
        let (r, x, base_bit) = (self.rex >> 2 & 1, self.rex >> 1 & 1, self.rex & 1);
        if b >> 6 == 3 || b & 7 != 4 {
            return Err(Stop::Undefined);
        }
        let sib = self.fb()? as u8;
        let (to, index, mask) = ((b >> 3 & 7 | r << 3) as usize, (sib >> 3 & 7 | x << 3) as usize, f.v.unwrap_or(0));
        let mut base = if sib & 7 == 5 && b >> 6 == 0 { self.fs32()? } else { self.c.reg[(sib & 7 | base_bit << 3) as usize] };
        match b >> 6 {
            1 => base = base.wrapping_add(self.fs8()?),
            2 => base = base.wrapping_add(self.fs32()?),
            _ => {}
        }
        if to == index || to == mask || index == mask {
            return Err(Stop::Undefined);
        }
        self.c.in_use |= 6;
        let (iw, w) = (if f.op & 1 == 1 { 64u32 } else { 32 }, if f.w { 64u32 } else { 32 });
        let count = (128 * f.lanes as u32 / iw).min(128 * f.lanes as u32 / w) as usize;
        let whole = |run: &Self, i: usize| -> [u64; 4] {
            let (low, high) = (run.lane(i, 0), run.lane(i, 1));
            [low[0], low[1], high[0], high[1]]
        };
        let get = |v: &[u64; 4], w: u32, i: usize| v[i * w as usize / 64] >> (i as u32 * w % 64) & (!0 >> (64 - w));
        let set = |v: &mut [u64; 4], w: u32, i: usize, e: u64| {
            let (at, by) = (i * w as usize / 64, i as u32 * w % 64);
            v[at] = v[at] & !((!0 >> (64 - w)) << by) | e << by;
        };
        let (indexes, mut left, mut v) = (whole(self, index), whole(self, mask), whole(self, to));
        let mut stopped = Ok(());
        let mut read = false;
        for i in 0..count {
            let wanted = get(&left, w, i) >> (w - 1) != 0;
            if stopped.is_ok() && wanted {
                let mut a = base.wrapping_add((sxl(get(&indexes, iw, i), iw) as u64) << (sib >> 6));
                if self.asz32 {
                    a &= 0xffff_ffff;
                }
                match self.rd(a.wrapping_add(self.seg_base()), w) {
                    Ok(e) => {
                        set(&mut v, w, i, e);
                        read = true;
                    }
                    Err(stop) => {
                        stopped = Err(stop);
                        self.c.partly = read;
                    }
                }
            }
            // What is left in the mask after a fault, as a Granite Rapids leaves it
            // (R237): the elements not done are all ones where they were wanted,
            // and zero where not.
            set(&mut left, w, i, if stopped.is_err() && wanted { !0 >> (64 - w) } else { 0 });
        }
        // Above the elements both registers are zero, after a fault too (seen for
        // the mask of 128 bits; taken to be so for the destination).
        for at in 0..4 {
            let kept = (count as u32 * w).saturating_sub(64 * at as u32).min(64);
            let keep = if kept == 0 { 0 } else { !0 >> (64 - kept) };
            v[at] &= keep;
            left[at] &= keep;
        }
        for (i, value) in [(mask, left), (to, v)] {
            self.c.xmm[i * 2] = value[0];
            self.c.xmm[i * 2 + 1] = value[1];
            self.c.ymm[i * 2] = value[2];
            self.c.ymm[i * 2 + 1] = value[3];
        }
        stopped
    }

    /// VPERMD and VPERMPS: each double of the result is the second source's double
    /// that the first source's names by its low three bits, across the 256 bits.
    fn permvar(&mut self, f: &Form) -> R<()> {
        let from = self.whole_second(f)?;
        let all = [elements(from[0], 32), elements(from[1], 32)].concat();
        let mut v = [[0; 2]; 2];
        for (k, lane) in v.iter_mut().enumerate() {
            let picked: Vec<i64> = elements(self.first(f, self.reg, k), 32).into_iter().map(|i| all[(i & 7) as usize]).collect();
            *lane = lane_from(&picked, 32);
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    /// VPERMQ and VPERMPD: each quad of the result is the source's quad that two
    /// bits of the byte name, across the 256 bits.
    fn permq(&mut self, f: &Form) -> R<()> {
        let from = self.whole_second(f)?;
        let byte = self.fb()?;
        let quads = [from[0][0], from[0][1], from[1][0], from[1][1]];
        let quad = |i: u32| quads[(byte >> (2 * i) & 3) as usize];
        self.put(f, self.reg, [[quad(0), quad(1)], [quad(2), quad(3)]]);
        Ok(())
    }

    /// VPSRLVD, VPSRLVQ, VPSRAVD, VPSLLVD, VPSLLVQ: each element of the first source
    /// shifted by the second's element in the same place; by the element's width
    /// or more it is zero, or all its sign.
    fn varshift(&mut self, f: &Form) -> R<()> {
        let (op, w) = (f.op, if f.w { 64u32 } else { 32 });
        self.lanewise(f, |a, b| {
            let shifted: Vec<i64> = elements(a, w)
                .into_iter()
                .zip(elements(b, w))
                .map(|(x, n)| {
                    let (bits, n) = (x as u64 & (!0 >> (64 - w)), n as u64 & (!0 >> (64 - w)));
                    match op {
                        0x46 => x >> n.min(w as u64 - 1),
                        _ if n >= w as u64 => 0,
                        0x45 => (bits >> n) as i64,
                        _ => (bits << n) as i64,
                    }
                })
                .collect();
            lane_from(&shifted, w)
        })
    }

    /// VPBROADCASTB, VPBROADCASTW, VPBROADCASTD, VPBROADCASTQ: the lowest element of
    /// an XMM register, or one element of memory, in every place of the result.
    fn vpbroadcast(&mut self, f: &Form) -> R<()> {
        let w = match f.op {
            0x78 => 8u32,
            0x79 => 16,
            0x58 => 32,
            _ => 64,
        };
        let one = if self.md == 3 { self.c.xmm[self.rm * 2] & (!0 >> (64 - w)) } else { self.rd(self.ea, w)? };
        let quad = (0..64 / w).fold(0, |all, i| all | one << (i * w));
        self.put(f, self.reg, [[quad; 2]; 2]);
        Ok(())
    }

    /// VPERM2F128: each half of the result is one of the four halves of the two
    /// sources (two bits of the byte name it), or zero (the bit above them).
    fn perm2f128(&mut self, f: &Form) -> R<()> {
        let b = self.whole_second(f)?;
        let byte = self.fb()?;
        let halves = [self.first(f, self.reg, 0), self.first(f, self.reg, 1), b[0], b[1]];
        let half = |by: u64| if by & 8 != 0 { [0; 2] } else { halves[(by & 3) as usize] };
        self.put(f, self.reg, [half(byte), half(byte >> 4)]);
        Ok(())
    }

    /// VINSERTF128: the first source with one half (the byte's bit 0) made the 128
    /// bits of the second.
    fn insertf128(&mut self, f: &Form) -> R<()> {
        let half = self.second(0)?;
        let byte = self.fb()?;
        let mut v = [self.first(f, self.reg, 0), self.first(f, self.reg, 1)];
        v[(byte & 1) as usize] = half;
        self.put(f, self.reg, v);
        Ok(())
    }

    /// VEXTRACTF128: one half of the register (the byte's bit 0) to an XMM register
    /// or 128 bits of memory.
    fn extractf128(&mut self, f: &Form) -> R<()> {
        let byte = self.fb()?;
        let half = self.lane(self.reg, (byte & 1) as usize);
        if self.md == 3 {
            self.put128(f, self.rm, half);
            return Ok(());
        }
        self.wr(self.ea, 64, half[0])?;
        self.wr(self.ea.wrapping_add(8), 64, half[1])
    }

    /// VBLENDVPS, VBLENDVPD, VPBLENDVB: each element of the result is the second
    /// source's where the element of the register named in the byte's high half
    /// has its top bit set, else the first source's.
    fn blendv4(&mut self, f: &Form) -> R<()> {
        let w = match f.op {
            0x4a => 32,
            0x4b => 64,
            _ => 8,
        };
        let b = self.whole_second(f)?;
        let by = (self.fb()? >> 4) as usize;
        let mut v = [[0; 2]; 2];
        for k in 0..f.lanes {
            let (x, y, mask) = (elements(self.first(f, self.reg, k), w), elements(b[k], w), elements(self.lane(by, k), w));
            let picked: Vec<i64> = (0..x.len()).map(|i| if mask[i] < 0 { y[i] } else { x[i] }).collect();
            v[k] = lane_from(&picked, w);
        }
        self.put(f, self.reg, v);
        Ok(())
    }

    // ---- F16C (R113) -------------------------------------------------------------------

    /// VCVTPH2PS: the four halves of 64 bits to an XMM register's singles, or the
    /// eight of 128 bits to a YMM register's (`soft::half_to_single`).
    fn ph2ps(&mut self, f: &Form) -> R<()> {
        let source = if f.lanes == 2 { self.second(0)? } else { [self.second64()?, 0] };
        let one = |h: u64| raised(super::soft::half_to_single(h as u16, mxcsr())) as u64;
        let singles = |q: u64, k: u32| one(q >> (32 * k)) | one(q >> (32 * k + 16)) << 32;
        self.put(f, self.reg, [[singles(source[0], 0), singles(source[0], 1)], [singles(source[1], 0), singles(source[1], 1)]]);
        Ok(())
    }

    /// VCVTPS2PH: the register's singles to halves, in the low part of an XMM
    /// register (the rest of it zero) or in memory of that size. Rounded as the
    /// byte's low two bits say, or as MXCSR does if its bit 2 is set
    /// (`soft::single_to_half`).
    fn ps2ph(&mut self, f: &Form) -> R<()> {
        let byte = self.fb()?;
        let mode = if byte & 4 != 0 { self.c.mxcsr >> 13 & 3 } else { byte as u32 & 3 };
        let one = |x: u64| raised(super::soft::single_to_half(x as u32, mode, mxcsr())) as u64;
        let halves = |q: u64| one(q) | one(q >> 32) << 16;
        let source = self.whole(f, self.reg);
        let out: Lane = [halves(source[0][0]) | halves(source[0][1]) << 32, if f.lanes == 2 { halves(source[1][0]) | halves(source[1][1]) << 32 } else { 0 }];
        if self.md == 3 {
            self.put128(f, self.rm, out);
            return Ok(());
        }
        self.wr(self.ea, 64, out[0])?;
        if f.lanes == 2 {
            self.wr(self.ea.wrapping_add(8), 64, out[1])?;
        }
        Ok(())
    }

    /// MPSADBW: eight sums of four bytes' differences, between four bytes of the
    /// second source (which four, the byte's low two bits) and each run of four
    /// that begins at one of eight places in the first (from byte 0, or from byte
    /// 4 if the byte's bit 2 is set).
    fn mpsadbw(&mut self, f: &Form) -> R<()> {
        let b = self.whole_second(f)?;
        let byte = self.fb()? as usize;
        let mut v = [[0; 2]; 2];
        for k in 0..f.lanes {
            let (x, y) = (bytes_of(self.first(f, self.reg, k)), bytes_of(b[k]));
            // The upper lane by the byte's next three bits (AVX2, R235).
            let byte = byte >> (3 * k);
            let (from, with) = ((byte >> 2 & 1) * 4, (byte & 3) * 4);
            let sums: Vec<i64> = (0..8).map(|i| (0..4).map(|j| x[from + i + j].abs_diff(y[with + j]) as i64).sum()).collect();
            v[k] = lane_from(&sums, 16);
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
                // A row of a later CPU is not there for the one r64m is in this
                // test. (That it is found as that CPU is the test `vectors`'s.)
                if row.since != 0 {
                    assert!(find(map, row.pp, row.op).is_none(), "{}: found by a CPU before its own", row.name);
                    continue;
                }
                let found = find(map, row.pp, row.op).expect(row.name);
                assert!(std::ptr::eq(found, row), "{}: another row is found for it", row.name);
            }
        }
        // And nothing where there is no row: MOVAPS behind F3h is no instruction,
        // and PBLENDVB has no form of MMX registers.
        assert!(find(0, 2, 0x28).is_none());
        assert!(find(1, 0, 0x10).is_none());
    }

    #[test]
    fn a_dot_product_of_what_is_not_a_number_is_hals() {
        // What hal's CPU gave (2026-11-30, R105), the operands and the byte tried
        // there natively: which not-a-number comes out says in what order the CPU
        // multiplies and adds.
        let (sa, qb, qc, n) = (0x7ff0_0000_0000_aaaau64, 0x7ff8_0000_0000_bbbbu64, 0xfff8_0000_0000_ccccu64, 0x4000_0000_0000_0000u64);
        let (rb, rc, four) = (0x7ff8_0000_0000_bbbbu64, 0xfff8_0000_0000_ccccu64, 0x4010_0000_0000_0000u64);
        let doubles: [([u64; 2], [u64; 2], u64, [u64; 2]); 14] = [
            ([sa, n], [qb, n], 0x11, [0x7ff8_0000_0000_aaaa, 0]),
            ([sa, n], [qb, n], 0x33, [0x7ff8_0000_0000_aaaa, 0x7ff8_0000_0000_aaaa]),
            ([sa, n], [qb, n], 0x23, [four, four]),
            ([qb, n], [sa, n], 0x31, [rb, 0]),
            ([qb, n], [qc, n], 0x33, [rb, rb]),
            ([n, qb], [n, qc], 0x11, [four, 0]),
            ([n, qb], [n, qc], 0x31, [rb, 0]),
            ([n, qb], [n, qc], 0x23, [rb, rb]),
            ([qb, qc], [n, n], 0x11, [rb, 0]),
            ([qb, qc], [n, n], 0x31, [rb, 0]),
            ([qb, qc], [n, n], 0x33, [rb, rc]),
            ([qb, qc], [n, n], 0x23, [rc, rc]),
            ([n, n], [qb, qc], 0x33, [rb, rc]),
            ([n, n], [qb, qc], 0x23, [rc, rc]),
        ];
        for (a, b, byte, hal) in doubles {
            assert_eq!(dppd(a, b, byte), hal, "dppd {a:x?} {b:x?} {byte:02x}");
        }
        let single = |e: [u32; 4]| [e[0] as u64 | (e[1] as u64) << 32, e[2] as u64 | (e[3] as u64) << 32];
        let (qa, qb, qc, qd, n) = (0x7fc0_aaaau32, 0x7fc0_bbbbu32, 0x7fc0_ccccu32, 0x7fc0_ddddu32, 0x4000_0000u32);
        let eight = 0x4100_0000u32;
        let singles: [([u32; 4], [u32; 4], u64, [u32; 4]); 8] = [
            ([qa, n, n, n], [qb, n, n, n], 0xff, [qa; 4]),
            ([qa, n, n, n], [qb, n, n, n], 0x3f, [qa; 4]),
            ([qa, n, n, n], [qb, n, n, n], 0xcf, [eight; 4]),
            ([qa, n, n, n], [qb, n, n, n], 0x1f, [qa; 4]),
            ([qa, qb, qc, qd], [n; 4], 0xff, [qb, qb, qd, qd]),
            ([qa, qb, qc, qd], [n; 4], 0x3f, [qb; 4]),
            ([qa, qb, qc, qd], [n; 4], 0xcf, [qd; 4]),
            ([qa, qb, qc, qd], [n; 4], 0x1f, [qa; 4]),
        ];
        for (a, b, byte, hal) in singles {
            assert_eq!(dpps(single(a), single(b), byte), single(hal), "dpps {a:x?} {b:x?} {byte:02x}");
        }
    }
}
