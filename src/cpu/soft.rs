//! Arithmetic of singles and doubles as SSE does it under MXCSR: rounded as MXCSR
//! says, with its two bits for denormals, and with the six flags (R116). Done on
//! whole numbers, so that it is the same whatever the host's own arithmetic does.
//!
//! `xtask float check`, on the real machine, holds this file to the CPU's
//! instructions (`xtask/src/oracle.rs`, which has this file too).

/// MXCSR's flags: an invalid operation, a denormal operand, a division by zero, a
/// result too large, a result too small and not exact, a result not exact.
pub const IE: u32 = 1;
pub const DE: u32 = 2;
pub const ZE: u32 = 4;
pub const OE: u32 = 8;
pub const UE: u32 = 16;
pub const PE: u32 = 32;
/// Denormal operands are taken as zeros.
const DAZ: u32 = 1 << 6;
/// A result too small for a normal number is made zero.
const FZ: u32 = 1 << 15;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Sqrt,
}

/// A format: how many bits its numbers have (32 or 64), and of those the fraction's.
#[derive(Clone, Copy)]
struct Format {
    bits: u32,
    fraction: u32,
}

const SINGLE: Format = Format { bits: 32, fraction: 23 };
const DOUBLE: Format = Format { bits: 64, fraction: 52 };
/// F16C's numbers of 16 bits.
const HALF: Format = Format { bits: 16, fraction: 10 };

impl Format {
    /// The precision: the fraction and the bit before it.
    fn p(self) -> u32 {
        self.fraction + 1
    }

    fn exponent_field(self) -> u64 {
        (1 << (self.bits - 1 - self.fraction)) - 1
    }

    /// The exponent of the smallest normal number's leading bit, and of the
    /// largest's.
    fn emin(self) -> i32 {
        2 - (self.exponent_field() as i32 + 1) / 2
    }

    fn emax(self) -> i32 {
        (self.exponent_field() as i32 - 1) / 2
    }

    fn sign(self) -> u64 {
        1 << (self.bits - 1)
    }

    fn infinity(self) -> u64 {
        self.exponent_field() << self.fraction
    }

    fn quiet(self) -> u64 {
        1 << (self.fraction - 1)
    }

    /// The not-a-number an invalid operation gives: quiet, with the sign set.
    fn indefinite(self) -> u64 {
        self.sign() | self.infinity() | self.quiet()
    }

    fn largest(self) -> u64 {
        self.infinity() - 1
    }
}

/// What an operand is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Zero,
    /// A number: its bits times two to the exponent.
    Number,
    Infinity,
    Quiet,
    Signalling,
}

#[derive(Clone, Copy)]
struct Operand {
    kind: Kind,
    negative: bool,
    bits: u128,
    exponent: i32,
    denormal: bool,
}

fn operand(f: Format, x: u64, mxcsr: u32) -> Operand {
    let negative = x & f.sign() != 0;
    let (e, fraction) = (x >> f.fraction & f.exponent_field(), x & ((1 << f.fraction) - 1));
    let none = Operand { kind: Kind::Zero, negative, bits: 0, exponent: 0, denormal: false };
    if e == f.exponent_field() {
        let kind = if fraction == 0 {
            Kind::Infinity
        } else if fraction & f.quiet() != 0 {
            Kind::Quiet
        } else {
            Kind::Signalling
        };
        return Operand { kind, ..none };
    }
    if e == 0 {
        if fraction == 0 || mxcsr & DAZ != 0 {
            return none;
        }
        return Operand { kind: Kind::Number, negative, bits: fraction as u128, exponent: f.emin() - f.fraction as i32, denormal: true };
    }
    Operand { kind: Kind::Number, negative, bits: (fraction | 1 << f.fraction) as u128, exponent: e as i32 - f.emax() - f.fraction as i32, denormal: false }
}

/// Should the kept bits go up by one? `lost` is what was dropped, against `half` of
/// the last place kept; `more` says there is something under even that.
fn up(rounding: u32, negative: bool, odd: bool, lost: u128, half: u128, more: bool) -> bool {
    match rounding {
        0 => lost > half || (lost == half && (more || odd)),
        1 => negative && (lost != 0 || more),
        2 => !negative && (lost != 0 || more),
        _ => false,
    }
}

/// The number `bits` times two to the `exponent` (and a little more, if `more`),
/// rounded into the format: its bits and its flags.
fn rounded(f: Format, negative: bool, mut bits: u128, mut exponent: i32, more: bool, mxcsr: u32) -> (u64, u32) {
    let rounding = mxcsr >> 13 & 3;
    let sign = if negative { f.sign() } else { 0 };
    let p = f.p();
    // Room under the precision, so that something is always dropped.
    let lead = 127 - bits.leading_zeros();
    if lead < p + 2 {
        bits <<= p + 2 - lead;
        exponent -= (p + 2 - lead) as i32;
    }
    let lead = 127 - bits.leading_zeros();
    // As if the exponent had no end: `p` bits kept.
    let drop = lead - (p - 1);
    let (mut kept, lost) = (bits >> drop, bits & ((1 << drop) - 1));
    let inexact = lost != 0 || more;
    let mut e = exponent + lead as i32;
    if up(rounding, negative, kept & 1 != 0, lost, 1 << (drop - 1), more) {
        kept += 1;
        if kept >> p != 0 {
            kept >>= 1;
            e += 1;
        }
    }
    if e > f.emax() {
        // Too large: infinity, or the largest number where the rounding goes the
        // other way.
        let to_infinity = match rounding {
            0 => true,
            1 => negative,
            2 => !negative,
            _ => false,
        };
        return (sign | if to_infinity { f.infinity() } else { f.largest() }, OE | PE);
    }
    if e >= f.emin() {
        let field = (e - f.emin() + 1) as u64;
        return (sign | field << f.fraction | kept as u64 & ((1 << f.fraction) - 1), if inexact { PE } else { 0 });
    }
    // Too small for a normal number, rounded so. Made zero if MXCSR says; else
    // rounded again where a denormal's last place is.
    if mxcsr & FZ != 0 {
        return (sign, UE | PE);
    }
    let drop = (f.emin() - f.fraction as i32 - exponent) as u32;
    let (mut kept, lost, half) = if drop >= 128 { (0, bits, u128::MAX) } else { (bits >> drop, bits & ((1 << drop) - 1), 1 << (drop - 1)) };
    let inexact = lost != 0 || more;
    if up(rounding, negative, kept & 1 != 0, lost, half, more) {
        kept += 1;
    }
    // (One more than the largest denormal is the smallest normal number, and is
    // written the same way.)
    (sign | kept as u64, if inexact { UE | PE } else { 0 })
}

/// One operation on the bits of its operands (the second alone, for the square
/// root) under MXCSR: the result's bits and the flags it raises.
fn done(f: Format, op: Op, a: u64, b: u64, mxcsr: u32) -> (u64, u32) {
    let (x, y) = (operand(f, a, mxcsr), operand(f, b, mxcsr));
    let unary = op == Op::Sqrt;
    // What is not a number comes out, the first operand's before the second's, made
    // quiet; a signalling one is an invalid operation.
    let nan = |o: &Operand| matches!(o.kind, Kind::Quiet | Kind::Signalling);
    if (!unary && nan(&x)) || nan(&y) {
        let invalid = (!unary && x.kind == Kind::Signalling) || y.kind == Kind::Signalling;
        let out = if !unary && nan(&x) { a } else { b };
        return (out | f.quiet(), if invalid { IE } else { 0 });
    }
    let flags = if (!unary && x.denormal) || y.denormal { DE } else { 0 };
    let rounding = mxcsr >> 13 & 3;
    let signed = |negative: bool, bits: u64| if negative { bits | f.sign() } else { bits };
    use Kind::{Infinity, Number, Zero};
    match op {
        Op::Add | Op::Sub => {
            let y_negative = y.negative != (op == Op::Sub);
            match (x.kind, y.kind) {
                (Infinity, Infinity) if x.negative != y_negative => (f.indefinite(), IE),
                (Infinity, _) => (signed(x.negative, f.infinity()), flags),
                (_, Infinity) => (signed(y_negative, f.infinity()), flags),
                // Zeros: of one sign, that sign; of both, plus, or minus where the
                // rounding is downward.
                (Zero, Zero) => (signed(if x.negative == y_negative { x.negative } else { rounding == 1 }, 0), flags),
                (Zero, _) => {
                    let (r, more) = rounded(f, y_negative, y.bits, y.exponent, false, mxcsr);
                    (r, flags | more)
                }
                (_, Zero) => {
                    let (r, more) = rounded(f, x.negative, x.bits, x.exponent, false, mxcsr);
                    (r, flags | more)
                }
                _ => {
                    // The larger exponent's first; the other's bits brought to its
                    // exponent, or, if it is too far under, taken as a little.
                    let ((big, big_negative), (small, small_negative)) =
                        if x.exponent >= y.exponent { ((x, x.negative), (y, y_negative)) } else { ((y, y_negative), (x, x.negative)) };
                    let apart = (big.exponent - small.exponent) as u32;
                    let (bits, exponent, negative, more) = if apart > 64 {
                        let bits = big.bits << 3;
                        if big_negative == small_negative { (bits, big.exponent - 3, big_negative, true) } else { (bits - 1, big.exponent - 3, big_negative, true) }
                    } else {
                        let (m, n) = (big.bits << apart, small.bits);
                        if big_negative == small_negative {
                            (m + n, small.exponent, big_negative, false)
                        } else if m >= n {
                            (m - n, small.exponent, big_negative, false)
                        } else {
                            (n - m, small.exponent, small_negative, false)
                        }
                    };
                    if bits == 0 {
                        return (signed(rounding == 1, 0), flags);
                    }
                    let (r, more) = rounded(f, negative, bits, exponent, more, mxcsr);
                    (r, flags | more)
                }
            }
        }
        Op::Mul => {
            let negative = x.negative != y.negative;
            match (x.kind, y.kind) {
                (Infinity, Zero) | (Zero, Infinity) => (f.indefinite(), IE),
                (Infinity, _) | (_, Infinity) => (signed(negative, f.infinity()), flags),
                (Zero, _) | (_, Zero) => (signed(negative, 0), flags),
                _ => {
                    let (r, more) = rounded(f, negative, x.bits * y.bits, x.exponent + y.exponent, false, mxcsr);
                    (r, flags | more)
                }
            }
        }
        Op::Div => {
            let negative = x.negative != y.negative;
            match (x.kind, y.kind) {
                (Infinity, Infinity) | (Zero, Zero) => (f.indefinite(), IE),
                (Infinity, _) => (signed(negative, f.infinity()), flags),
                (_, Infinity) | (Zero, _) => (signed(negative, 0), flags),
                // A division by zero is flagged alone: not with the denormal that was
                // divided (hal, R116).
                (Number, Zero) => (signed(negative, f.infinity()), ZE),
                _ => {
                    // Both with their leading bits in one place, then 64 bits of
                    // quotient and whether anything is left.
                    let (m, n) = (x.bits << x.bits.leading_zeros() - 64, y.bits << y.bits.leading_zeros() - 64);
                    let (ex, ey) = (x.exponent - (x.bits.leading_zeros() as i32 - 64), y.exponent - (y.bits.leading_zeros() as i32 - 64));
                    let wide = m << 63;
                    let (q, left) = (wide / n, wide % n);
                    let (r, more) = rounded(f, negative, q, ex - ey - 63, left != 0, mxcsr);
                    (r, flags | more)
                }
            }
        }
        Op::Sqrt => match y.kind {
            Zero => (signed(y.negative, 0), flags),
            _ if y.negative => (f.indefinite(), IE),
            Infinity => (f.infinity(), flags),
            _ => {
                // The bits made 126 or 127 long with an even exponent, and their
                // whole root with whether it is exact.
                let lead = 127 - y.bits.leading_zeros();
                let mut shift = 126 - lead;
                if (y.exponent - shift as i32) % 2 != 0 {
                    shift -= 1;
                }
                let (n, exponent) = (y.bits << shift, y.exponent - shift as i32);
                let root = root_of(n);
                let (r, more) = rounded(f, false, root, exponent / 2, root * root != n, mxcsr);
                (r, flags | more)
            }
        },
    }
}

/// A product and a sum rounded once (FMA, R234). `o` is the instruction's three
/// operands in its own order and `form` says which is which: 0 for the forms named
/// 132 (the first times the third, the second added), 1 for 213 (the second times
/// the first, the third added), 2 for 231 (the second times the third, the first
/// added). The product's sign is turned if `minus_product`, the addend's if
/// `minus_addend`.
fn fused_of(f: Format, form: u32, minus_product: bool, minus_addend: bool, o: [u64; 3], mxcsr: u32) -> (u64, u32) {
    let (xi, yi, zi) = match form {
        0 => (0, 2, 1),
        1 => (1, 0, 2),
        _ => (1, 2, 0),
    };
    let all = [operand(f, o[0], mxcsr), operand(f, o[1], mxcsr), operand(f, o[2], mxcsr)];
    let (x, y, z) = (all[xi], all[yi], all[zi]);
    // What is not a number comes out, made quiet: of the two that are multiplied
    // before the one that is added, and of those two the one named first above (as
    // found on a Granite Rapids, R234: for the forms named 132 the instruction's
    // first operand, then its third, then its second). A signalling one is an
    // invalid operation.
    if let Some(i) = [xi, yi, zi].into_iter().find(|&i| is_nan(&all[i])) {
        let invalid = all.iter().any(|a| a.kind == Kind::Signalling);
        return (o[i] | f.quiet(), if invalid { IE } else { 0 });
    }
    let flags = if x.denormal || y.denormal || z.denormal { DE } else { 0 };
    let rounding = mxcsr >> 13 & 3;
    let signed = |negative: bool, bits: u64| if negative { bits | f.sign() } else { bits };
    let p_negative = (x.negative != y.negative) != minus_product;
    let z_negative = z.negative != minus_addend;
    use Kind::{Infinity, Zero};
    match (x.kind, y.kind, z.kind) {
        (Infinity, Zero, _) | (Zero, Infinity, _) => (f.indefinite(), IE),
        (Infinity, _, Infinity) | (_, Infinity, Infinity) if p_negative != z_negative => (f.indefinite(), IE),
        (Infinity, _, _) | (_, Infinity, _) => (signed(p_negative, f.infinity()), flags),
        (_, _, Infinity) => (signed(z_negative, f.infinity()), flags),
        // A product that is zero: the addend, or of two zeros as a sum has it.
        (Zero, _, Zero) | (_, Zero, Zero) => (signed(if p_negative == z_negative { p_negative } else { rounding == 1 }, 0), flags),
        (Zero, _, _) | (_, Zero, _) => {
            let (r, more) = rounded(f, z_negative, z.bits, z.exponent, false, mxcsr);
            (r, flags | more)
        }
        (_, _, Zero) => {
            let (r, more) = rounded(f, p_negative, x.bits * y.bits, x.exponent + y.exponent, false, mxcsr);
            (r, flags | more)
        }
        _ => {
            // Both with their leading bits at bit 125; the one of the smaller
            // exponent brought to the other's, what falls off kept as a little.
            // (The product has at most 106 bits: nothing falls off unless the two
            // are at least 20 places apart, and then no more than one bit cancels.)
            let at_125 = |bits: u128, exponent: i32| {
                let shift = bits.leading_zeros() as i32 - 2;
                (bits << shift, exponent - shift)
            };
            let (p, pe) = at_125(x.bits * y.bits, x.exponent + y.exponent);
            let (a, ae) = at_125(z.bits, z.exponent);
            let p_first = pe > ae || (pe == ae && p >= a);
            let ((big, e, negative), (small, small_e, small_negative)) = if p_first { ((p, pe, p_negative), (a, ae, z_negative)) } else { ((a, ae, z_negative), (p, pe, p_negative)) };
            let apart = (e - small_e) as u32;
            let (near, more) = if apart >= 127 { (0, true) } else { (small >> apart, small & ((1u128 << apart) - 1) != 0) };
            let bits = if negative == small_negative { big + near } else { big - near - more as u128 };
            if bits == 0 && !more {
                return (signed(rounding == 1, 0), flags);
            }
            let (r, raised) = rounded(f, negative, bits, e, more, mxcsr);
            (r, flags | raised)
        }
    }
}

/// The fused multiply-add of three numbers of `bits` bits (32 or 64): see `fused_of`.
pub fn fused(bits: u32, form: u32, minus_product: bool, minus_addend: bool, o: [u64; 3], mxcsr: u32) -> (u64, u32) {
    fused_of(format(bits), form, minus_product, minus_addend, o, mxcsr)
}

/// The largest whole number whose square is not more than `n`.
fn root_of(n: u128) -> u128 {
    let (mut root, mut bit) = (0u128, 1u128 << 126);
    let mut left = n;
    while bit != 0 {
        if left >= root + bit {
            left -= root + bit;
            root = (root >> 1) + bit;
        } else {
            root >>= 1;
        }
        bit >>= 2;
    }
    root
}

/// The operation on two singles' bits.
pub fn single(op: Op, a: u32, b: u32, mxcsr: u32) -> (u32, u32) {
    let (r, flags) = done(SINGLE, op, a as u64, b as u64, mxcsr);
    (r as u32, flags)
}

/// And on two doubles'.
pub fn double(op: Op, a: u64, b: u64, mxcsr: u32) -> (u64, u32) {
    done(DOUBLE, op, a, b, mxcsr)
}

// ---- The rest: the smaller and the larger, comparisons, conversions, whole numbers ----

fn is_nan(o: &Operand) -> bool {
    matches!(o.kind, Kind::Quiet | Kind::Signalling)
}

/// Which of two operands that are numbers, zeros or infinities is the larger.
fn order(x: &Operand, y: &Operand) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    // By size first: 0 for a zero, the place of the leading bit for a number, and
    // more than any for infinity.
    let size = |o: &Operand| match o.kind {
        Kind::Zero => (i32::MIN, 0u128),
        Kind::Infinity => (i32::MAX, 0),
        _ => (o.exponent + 127 - o.bits.leading_zeros() as i32, o.bits << o.bits.leading_zeros()),
    };
    let (sx, sy) = (size(x), size(y));
    let (zx, zy) = (x.kind == Kind::Zero, y.kind == Kind::Zero);
    match (x.negative && !zx, y.negative && !zy) {
        _ if zx && zy => Equal,
        (false, true) => Greater,
        (true, false) => Less,
        (false, false) => sx.cmp(&sy),
        (true, true) => sy.cmp(&sx),
    }
}

/// MIN and MAX: the second operand if either is not a number (an invalid operation),
/// or if they are equal (zeros of both signs are); else the smaller or the larger.
fn least(f: Format, larger: bool, a: u64, b: u64, mxcsr: u32) -> (u64, u32) {
    let (x, y) = (operand(f, a, mxcsr), operand(f, b, mxcsr));
    // (A denormal taken as a zero comes out as that zero, whichever way it is
    // chosen: hal, R116.)
    let out = |bits: u64, chosen: &Operand| if chosen.kind == Kind::Zero { bits & f.sign() } else { bits };
    if is_nan(&x) || is_nan(&y) {
        return (out(b, &y), IE);
    }
    let flags = if x.denormal || y.denormal { DE } else { 0 };
    let first = match order(&x, &y) {
        std::cmp::Ordering::Less => !larger,
        std::cmp::Ordering::Greater => larger,
        _ => false,
    };
    (if first { out(a, &x) } else { out(b, &y) }, flags)
}

/// A comparison by one of the 32 predicates (the legacy encoding reaches the first
/// 8): whether it holds, and the flags. A signalling not-number is an invalid
/// operation for every predicate; a quiet one for those that signal.
fn compared(f: Format, predicate: u32, a: u64, b: u64, mxcsr: u32) -> (bool, u32) {
    use std::cmp::Ordering::*;
    let (x, y) = (operand(f, a, mxcsr), operand(f, b, mxcsr));
    let unordered = is_nan(&x) || is_nan(&y);
    let signals = matches!(predicate & 15, 1 | 2 | 5 | 6 | 9 | 10 | 13 | 14) != (predicate & 16 != 0);
    let invalid = x.kind == Kind::Signalling || y.kind == Kind::Signalling || (unordered && signals);
    let flags = if invalid {
        IE
    } else if !unordered && (x.denormal || y.denormal) {
        DE
    } else {
        0
    };
    let how = if unordered { None } else { Some(order(&x, &y)) };
    let holds = match predicate & 15 {
        0 => how == Some(Equal),
        1 => how == Some(Less),
        2 => matches!(how, Some(Less | Equal)),
        3 => how.is_none(),
        4 => how != Some(Equal),
        5 => how != Some(Less),
        6 => !matches!(how, Some(Less | Equal)),
        7 => how.is_some(),
        8 => how.is_none() || how == Some(Equal),
        9 => how.is_none() || how == Some(Less),
        10 => how != Some(Greater),
        11 => false,
        12 => matches!(how, Some(Less | Greater)),
        13 => matches!(how, Some(Greater | Equal)),
        14 => how == Some(Greater),
        _ => true,
    };
    (holds, flags)
}

/// COMISS and UCOMISS (and the SD ones): ZF, PF and CF as they lie in RFLAGS, and
/// the flags. Any not-number is an invalid operation for COMISS; a signalling one
/// alone for UCOMISS.
fn ordered(f: Format, quiet: bool, a: u64, b: u64, mxcsr: u32) -> (u64, u32) {
    let (x, y) = (operand(f, a, mxcsr), operand(f, b, mxcsr));
    if is_nan(&x) || is_nan(&y) {
        let invalid = !quiet || x.kind == Kind::Signalling || y.kind == Kind::Signalling;
        return (0x45, if invalid { IE } else { 0 });
    }
    let flags = if x.denormal || y.denormal { DE } else { 0 };
    let bits = match order(&x, &y) {
        std::cmp::Ordering::Less => 0x01,
        std::cmp::Ordering::Equal => 0x40,
        _ => 0,
    };
    (bits, flags)
}

/// A whole number with a sign, of 64 bits, as a number of the format.
fn of_integer(f: Format, v: i64, mxcsr: u32) -> (u64, u32) {
    if v == 0 {
        return (0, 0);
    }
    rounded(f, v < 0, v.unsigned_abs() as u128, 0, false, mxcsr)
}

/// A number of one format as one of the other. What is not a number keeps its sign
/// and the top of what it carries, and is made quiet.
fn converted(from: Format, to: Format, a: u64, mxcsr: u32) -> (u64, u32) {
    let x = operand(from, a, mxcsr);
    let sign = if x.negative { to.sign() } else { 0 };
    match x.kind {
        Kind::Quiet | Kind::Signalling => {
            let carried = a & ((1 << from.fraction) - 1);
            let carried = if to.fraction >= from.fraction { carried << (to.fraction - from.fraction) } else { carried >> (from.fraction - to.fraction) };
            (sign | to.infinity() | to.quiet() | carried, if x.kind == Kind::Signalling { IE } else { 0 })
        }
        Kind::Infinity => (sign | to.infinity(), 0),
        Kind::Zero => (sign, 0),
        Kind::Number => {
            let (r, more) = rounded(to, x.negative, x.bits, x.exponent, false, mxcsr);
            (r, more | if x.denormal { DE } else { 0 })
        }
    }
}

/// A number as a whole number of `width` bits (32 or 64) with a sign: rounded as
/// MXCSR says, or cut off. What does not fit, and what is not a number, gives the
/// most negative number and is an invalid operation.
fn to_integer(f: Format, a: u64, width: u32, cut: bool, mxcsr: u32) -> (u64, u32) {
    let x = operand(f, a, mxcsr);
    let indefinite = if width == 64 { 1u64 << 63 } else { 1 << 31 };
    let rounding = if cut { 3 } else { mxcsr >> 13 & 3 };
    match x.kind {
        Kind::Zero => (0, 0),
        Kind::Number => {
            let (kept, inexact) = if x.exponent >= 0 {
                if x.exponent >= 64 {
                    return (indefinite, IE);
                }
                (x.bits << x.exponent, false)
            } else {
                let drop = (-x.exponent) as u32;
                let (kept, lost, half) = if drop >= 128 { (0, x.bits, u128::MAX) } else { (x.bits >> drop, x.bits & ((1 << drop) - 1), 1 << (drop - 1)) };
                (kept + up(rounding, x.negative, kept & 1 != 0, lost, half, false) as u128, lost != 0)
            };
            let limit = 1u128 << (width - 1);
            if kept > limit || (kept == limit && !x.negative) {
                return (indefinite, IE);
            }
            let v = if x.negative { (kept as u64).wrapping_neg() } else { kept as u64 };
            (if width == 64 { v } else { v & 0xffff_ffff }, if inexact { PE } else { 0 })
        }
        _ => (indefinite, IE),
    }
}

/// ROUND: a number made a whole number in its own format, by the byte's low two
/// bits or, with its bit 2, as MXCSR says; not exact is flagged unless the byte's
/// bit 3 is set.
fn whole(f: Format, a: u64, byte: u32, mxcsr: u32) -> (u64, u32) {
    let x = operand(f, a, mxcsr);
    let rounding = if byte & 4 != 0 { mxcsr >> 13 & 3 } else { byte & 3 };
    let sign = if x.negative { f.sign() } else { 0 };
    match x.kind {
        Kind::Quiet | Kind::Signalling => (a | f.quiet(), if x.kind == Kind::Signalling { IE } else { 0 }),
        Kind::Infinity => (a, 0),
        Kind::Zero => (sign, 0),
        Kind::Number => {
            if x.exponent >= 0 {
                return (a, 0);
            }
            let drop = (-x.exponent) as u32;
            let (kept, lost, half) = if drop >= 128 { (0, x.bits, u128::MAX) } else { (x.bits >> drop, x.bits & ((1 << drop) - 1), 1 << (drop - 1)) };
            let kept = kept + up(rounding, x.negative, kept & 1 != 0, lost, half, false) as u128;
            let flags = if lost != 0 && byte & 8 == 0 { PE } else { 0 };
            if kept == 0 {
                return (sign, flags);
            }
            (rounded(f, x.negative, kept, 0, false, mxcsr & !FZ).0, flags)
        }
    }
}

/// The formats by their width in bits, for what is asked from outside.
fn format(bits: u32) -> Format {
    if bits == 32 { SINGLE } else { DOUBLE }
}

/// MIN (`larger` false) or MAX of two numbers of `bits` bits.
pub fn min_max(bits: u32, larger: bool, a: u64, b: u64, mxcsr: u32) -> (u64, u32) {
    least(format(bits), larger, a, b, mxcsr)
}

/// A comparison by a predicate of five bits.
pub fn compare(bits: u32, predicate: u32, a: u64, b: u64, mxcsr: u32) -> (bool, u32) {
    compared(format(bits), predicate, a, b, mxcsr)
}

/// COMISS (`quiet` false) or UCOMISS, and the SD ones.
pub fn comi(bits: u32, quiet: bool, a: u64, b: u64, mxcsr: u32) -> (u64, u32) {
    ordered(format(bits), quiet, a, b, mxcsr)
}

/// A whole number of 64 bits as a number of `bits` bits.
pub fn from_integer(bits: u32, v: i64, mxcsr: u32) -> (u64, u32) {
    of_integer(format(bits), v, mxcsr)
}

/// A single as a double (`to` 64) or a double as a single (`to` 32).
pub fn convert(to: u32, a: u64, mxcsr: u32) -> (u64, u32) {
    if to == 64 { converted(SINGLE, DOUBLE, a, mxcsr) } else { converted(DOUBLE, SINGLE, a, mxcsr) }
}

/// A number of `bits` bits as a whole number of `width` bits.
pub fn integer(bits: u32, a: u64, width: u32, cut: bool, mxcsr: u32) -> (u64, u32) {
    to_integer(format(bits), a, width, cut, mxcsr)
}

/// ROUND of a number of `bits` bits.
pub fn round(bits: u32, a: u64, byte: u32, mxcsr: u32) -> (u64, u32) {
    whole(format(bits), a, byte, mxcsr)
}

/// VCVTPH2PS: a number of 16 bits as a single. Every one is a single exactly. A
/// denormal of 16 bits is a number like any other here: not taken as zero whatever
/// MXCSR says, and not flagged (hal, R116).
pub fn half_to_single(h: u16, mxcsr: u32) -> (u32, u32) {
    let (x, flags) = converted(HALF, SINGLE, h as u64, mxcsr & !DAZ);
    (x as u32, flags & !DE)
}

/// VCVTPS2PH: a single as a number of 16 bits, by one of the four roundings (the
/// instruction's own, or MXCSR's: the caller says which). A result too small is a
/// denormal of 16 bits whatever MXCSR says of flushing to zero (hal, R116).
pub fn single_to_half(x: u32, rounding: u32, mxcsr: u32) -> (u16, u32) {
    let (h, flags) = converted(SINGLE, HALF, x as u64, mxcsr & !(3 << 13) & !FZ | rounding << 13);
    (h as u16, flags)
}
