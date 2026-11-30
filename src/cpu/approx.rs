//! RCPSS and RSQRTSS as an Ivy Bridge answers them (R103): not 1/x and 1/sqrt(x)
//! rounded, but 12 bits from a table of 2048, under an exponent worked out from the
//! operand's.
//!
//! The tables are the CPU's own: taken on the real machine by `xtask approx tables`,
//! and the two functions here were held to its instructions for every one of the
//! 2^32 operands by `xtask approx check` (`xtask/src/oracle.rs`, which has this file
//! too). Another maker's CPU, and another generation's, answers otherwise; r64m says
//! it is this one.

const SIGN: u32 = 0x8000_0000;
const INFINITY: u32 = 0x7f80_0000;
const QUIET: u32 = 0x0040_0000;

/// RCPSS: about 1/x.
pub fn rcp(x: u32) -> u32 {
    let (sign, e, fraction) = (x & SIGN, (x >> 23 & 0xff) as i32, x & 0x7f_ffff);
    match e {
        // Zero and the denormals: infinity.
        0 => sign | INFINITY,
        // Infinity: zero. Not a number: the same, made quiet.
        255 if fraction == 0 => sign,
        255 => x | QUIET,
        _ => {
            let out = 253 - e;
            // Too small for a normal number: zero.
            if out <= 0 { sign } else { sign | (out as u32) << 23 | (RCP[(fraction >> 12) as usize] as u32) << 11 }
        }
    }
}

/// RSQRTSS: about 1/sqrt(x).
pub fn rsqrt(x: u32) -> u32 {
    let (sign, e, fraction) = (x & SIGN, (x >> 23 & 0xff) as i32, x & 0x7f_ffff);
    match e {
        // Zero and the denormals, of either sign: infinity of that sign.
        0 => sign | INFINITY,
        255 if fraction != 0 => x | QUIET,
        // Less than zero: the default not-a-number.
        _ if sign != 0 => 0xffc0_0000,
        255 => 0,
        _ => {
            // The table's first half is for an even exponent (as 2.0's), its second
            // for an odd one (as 1.0's).
            let odd = (e & 1) as u32;
            // 126 less half the exponent's distance from 1.0's, rounded down.
            let out = 126 - ((e - 127) >> 1);
            (out as u32) << 23 | (RSQRT[(odd << 10 | fraction >> 13) as usize] as u32) << 11
        }
    }
}

include!("approx_tables.rs");
