//! Numbers of 16 bits (IEEE 754's binary16: a sign, five bits of exponent, ten of
//! fraction) to singles and back, as F16C's two instructions do it (R113).
//!
//! `xtask half check`, on the real machine, holds this file to the CPU's VCVTPH2PS
//! for every half and to its VCVTPS2PH for every single under every rounding
//! (`xtask/src/oracle.rs`, which has this file too).

/// A half as a single: every half is one exactly. What is not a number keeps its
/// sign and its bits, at the top of the single's fraction, and is made quiet.
pub fn to_single(h: u16) -> u32 {
    let (sign, e, f) = ((h as u32 >> 15) << 31, (h >> 10 & 31) as u32, (h & 0x3ff) as u32);
    match (e, f) {
        (31, 0) => sign | 0x7f80_0000,
        (31, _) => sign | 0x7fc0_0000 | f << 13,
        (0, 0) => sign,
        (0, _) => {
            // A denormal: its leading bit moved up to be the one that is not written.
            let up = f.leading_zeros() - 21;
            sign | (113 - up) << 23 | (f << up & 0x3ff) << 13
        }
        _ => sign | (e + 112) << 23 | f << 13,
    }
}

/// A single as a half, rounded: `mode` 0 to the nearest (the even one of two as
/// near), 1 down, 2 up, 3 toward zero. Too large for a half: infinity, or the
/// largest half where the rounding goes the other way. What is not a number keeps
/// its sign and the top ten bits it carries, and is made quiet.
pub fn to_half(x: u32, mode: u8) -> u16 {
    let (sign, e, f) = ((x >> 31) as u16, (x >> 23 & 0xff) as i32, x & 0x7f_ffff);
    let negative = sign != 0;
    let sign = sign << 15;
    if e == 255 {
        return if f == 0 { sign | 0x7c00 } else { sign | 0x7e00 | (f >> 13) as u16 };
    }
    if e == 0 && f == 0 {
        return sign;
    }
    // The number is `m` times two to the `scale`.
    let (m, scale) = if e == 0 { (f, -149) } else { (f | 0x80_0000, e - 150) };
    // Where its leading bit stands, and what the last place of the half is worth:
    // ten places under the leading bit, but never less than a denormal's.
    let lead = scale + 31 - m.leading_zeros() as i32;
    let unit = lead.max(-14) - 10;
    let drop = (unit - scale) as u32;
    // What is kept, and what is dropped against half of the last place.
    let (kept, lost, half) = if drop >= 32 { (0, m as u64, 1u64 << 40) } else { (m >> drop, (m & ((1 << drop) - 1)) as u64, 1u64 << (drop - 1)) };
    let up = match mode {
        0 => lost > half || (lost == half && kept & 1 != 0),
        1 => negative && lost != 0,
        2 => !negative && lost != 0,
        _ => false,
    };
    let kept = kept + up as u32;
    // A normal half: its exponent, and the kept bits without the leading one (one
    // more than fits there carries into the exponent of itself). A denormal: the
    // kept bits as they are.
    let bits = if lead >= -14 { (((lead + 15) as u32) << 10) + (kept - 0x400) } else { kept };
    if bits >= 0x7c00 {
        // Past the largest half: infinity where the rounding goes that way.
        let to_infinity = match mode {
            0 => true,
            1 => negative,
            2 => !negative,
            _ => false,
        };
        return sign | if to_infinity { 0x7c00 } else { 0x7bff };
    }
    sign | bits as u16
}
