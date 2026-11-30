//! SSE4.2's comparison of two strings (PCMPESTRM, PCMPESTRI, PCMPISTRM, PCMPISTRI) as
//! a function of its operands alone (R107).
//!
//! `xtask strings check`, on the real machine, holds this file to the CPU's four
//! instructions (`xtask/src/oracle.rs`, which has this file too).

/// What a comparison comes to, before it is given as an index or as a mask.
pub struct Compared {
    /// A bit for each element of the second string (the manual's IntRes2).
    pub bits: u32,
    /// How many elements a string has: 16 bytes or 8 words.
    pub count: u32,
    /// CF, ZF, SF and OF as they lie in RFLAGS; AF and PF are cleared.
    pub flags: u64,
}

const CF: u64 = 0x001;
const ZF: u64 = 0x040;
const SF: u64 = 0x080;
const OF: u64 = 0x800;

/// A length as a register gives it: its size without its sign, and no more than the
/// string holds. The register is 32 bits wide, or 64 with REX.W.
fn given(register: u64, wide: bool, count: u32) -> u32 {
    let length = if wide { (register as i64).unsigned_abs() } else { (register as u32 as i32).unsigned_abs() as u64 };
    length.min(count as u64) as u32
}

/// Compares `first` (the register operand: a set, ranges, or what is looked for) with
/// `second` (the register or memory operand: what is looked through), as `byte`
/// says:
/// - bit 0: the elements are words, not bytes; bit 1: they have signs;
/// - bits 2 and 3: an element of the second equal to any of the first; within any
///   of the ranges that the first's pairs are; equal to the first's at the same
///   place; or the first found whole in the second from that place on;
/// - bits 4 and 5: the answer as it is, turned over, as it is, or turned over
///   within the second string's length.
///
/// `lengths` is RAX and RDX and whether they are 64 bits wide, for the two
/// instructions that are given lengths; without it a string ends at its first zero.
pub fn compare(first: u128, second: u128, lengths: Option<(u64, u64, bool)>, byte: u8) -> Compared {
    let (width, count) = if byte & 1 != 0 { (16u32, 8u32) } else { (8, 16) };
    let signed = byte & 2 != 0;
    let element = |string: u128, i: u32| -> i32 {
        let raw = (string >> (i * width)) as u32 & ((1 << width) - 1);
        if !signed {
            raw as i32
        } else if width == 8 {
            raw as u8 as i8 as i32
        } else {
            raw as u16 as i16 as i32
        }
    };
    let ends = |string: u128| (0..count).find(|&i| element(string, i) == 0).unwrap_or(count);
    let (len1, len2) = match lengths {
        Some((a, d, wide)) => (given(a, wide, count), given(d, wide, count)),
        None => (ends(first), ends(second)),
    };
    let mut bits = 0u32;
    for j in 0..count {
        let holds = match byte >> 2 & 3 {
            0 => j < len2 && (0..len1).any(|i| element(second, j) == element(first, i)),
            1 => j < len2 && (0..len1 / 2).any(|pair| element(second, j) >= element(first, 2 * pair) && element(second, j) <= element(first, 2 * pair + 1)),
            // Past both strings' ends they are equal; past one's, not.
            2 => match (j < len1, j < len2) {
                (true, true) => element(first, j) == element(second, j),
                (false, false) => true,
                _ => false,
            },
            // Past the first string's end there is nothing left to find; past the
            // second's, it is not there.
            _ => (0..count - j).all(|i| i >= len1 || (j + i < len2 && element(second, j + i) == element(first, i))),
        };
        bits |= (holds as u32) << j;
    }
    let all = (1u32 << count) - 1;
    bits = match byte >> 4 & 3 {
        1 => bits ^ all,
        3 => bits ^ ((1u32 << len2) - 1),
        _ => bits,
    };
    let mut flags = 0;
    if bits != 0 {
        flags |= CF;
    }
    if len2 < count {
        flags |= ZF;
    }
    if len1 < count {
        flags |= SF;
    }
    if bits & 1 != 0 {
        flags |= OF;
    }
    Compared { bits, count, flags }
}

impl Compared {
    /// The answer as an index (PCMPESTRI, PCMPISTRI): of the lowest bit set, or with
    /// the byte's bit 6 of the highest; the count of elements if none is.
    pub fn index(&self, byte: u8) -> u32 {
        if self.bits == 0 {
            self.count
        } else if byte & 0x40 != 0 {
            31 - self.bits.leading_zeros()
        } else {
            self.bits.trailing_zeros()
        }
    }

    /// The answer as a mask (PCMPESTRM, PCMPISTRM): the bits themselves, or with the
    /// byte's bit 6 each bit made a whole element of ones or zeros.
    pub fn mask(&self, byte: u8) -> u128 {
        if byte & 0x40 == 0 {
            return self.bits as u128;
        }
        let width = 128 / self.count;
        (0..self.count).filter(|i| self.bits >> i & 1 != 0).fold(0, |mask, i| mask | (u128::MAX >> (128 - width)) << (i * width))
    }
}
