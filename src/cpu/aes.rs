//! The steps of AES as the instructions of AES-NI use them (FIPS 197), on a state of
//! sixteen bytes: byte `r + 4 * c` is the state's row `r`, column `c`. And the
//! product of two numbers of 64 bits without carries (PCLMULQDQ). (R109.)

/// A byte times two in the field of AES (the polynomial x^8 + x^4 + x^3 + x + 1).
const fn twice(x: u8) -> u8 {
    x << 1 ^ if x & 0x80 != 0 { 0x1b } else { 0 }
}

/// The product of two bytes in that field.
const fn times(mut x: u8, mut y: u8) -> u8 {
    let mut product = 0;
    while y != 0 {
        if y & 1 != 0 {
            product ^= x;
        }
        x = twice(x);
        y >>= 1;
    }
    product
}

/// The S-box: each byte's inverse in the field (zero's is zero), then the standard's
/// change of its bits. Made when r64m is built.
const fn s_box() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut x = 0;
    while x < 256 {
        // The inverse: the byte to the power 254.
        let mut inverse = 1u8;
        let mut i = 0;
        while i < 254 {
            inverse = times(inverse, x as u8);
            i += 1;
        }
        if x == 0 {
            inverse = 0;
        }
        table[x] = inverse ^ inverse.rotate_left(1) ^ inverse.rotate_left(2) ^ inverse.rotate_left(3) ^ inverse.rotate_left(4) ^ 0x63;
        x += 1;
    }
    table
}

const fn inverted(table: &[u8; 256]) -> [u8; 256] {
    let mut back = [0u8; 256];
    let mut x = 0;
    while x < 256 {
        back[table[x] as usize] = x as u8;
        x += 1;
    }
    back
}

static S: [u8; 256] = s_box();
static S_BACK: [u8; 256] = inverted(&S);

/// Each byte through the S-box, or back through it.
fn sub_bytes(state: [u8; 16], back: bool) -> [u8; 16] {
    state.map(|b| if back { S_BACK[b as usize] } else { S[b as usize] })
}

/// Row `r` turned left by `r` columns, or back to the right.
fn shift_rows(state: [u8; 16], back: bool) -> [u8; 16] {
    std::array::from_fn(|i| {
        let (r, c) = (i % 4, i / 4);
        state[r + 4 * if back { (c + 4 - r) % 4 } else { (c + r) % 4 }]
    })
}

/// Each column multiplied by the standard's matrix, or by its inverse.
fn mix_columns(state: [u8; 16], back: bool) -> [u8; 16] {
    let by: [u8; 4] = if back { [14, 11, 13, 9] } else { [2, 3, 1, 1] };
    std::array::from_fn(|i| {
        let (r, c) = (i % 4, i / 4);
        (0..4).fold(0, |sum, k| sum ^ times(by[(k + 4 - r) % 4], state[k + 4 * c]))
    })
}

fn with_key(state: [u8; 16], key: [u8; 16]) -> [u8; 16] {
    std::array::from_fn(|i| state[i] ^ key[i])
}

/// AESENC (`last`: AESENCLAST, which does not mix the columns).
pub fn encrypt(state: [u8; 16], key: [u8; 16], last: bool) -> [u8; 16] {
    let state = sub_bytes(shift_rows(state, false), false);
    with_key(if last { state } else { mix_columns(state, false) }, key)
}

/// AESDEC and AESDECLAST.
pub fn decrypt(state: [u8; 16], key: [u8; 16], last: bool) -> [u8; 16] {
    let state = sub_bytes(shift_rows(state, true), true);
    with_key(if last { state } else { mix_columns(state, true) }, key)
}

/// AESIMC: the columns mixed back.
pub fn mix_back(state: [u8; 16]) -> [u8; 16] {
    mix_columns(state, true)
}

/// AESKEYGENASSIST: of the source's second and fourth words, each through the S-box,
/// and that turned by a byte with the constant put into its low byte.
pub fn key_assist(source: [u8; 16], constant: u8) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (half, word) in [1usize, 3].into_iter().enumerate() {
        let subbed: [u8; 4] = std::array::from_fn(|i| S[source[4 * word + i] as usize]);
        let turned = [subbed[1] ^ constant, subbed[2], subbed[3], subbed[0]];
        out[8 * half..8 * half + 4].copy_from_slice(&subbed);
        out[8 * half + 4..8 * half + 8].copy_from_slice(&turned);
    }
    out
}

/// The product of two numbers of 64 bits where addition is exclusive-or.
pub fn carryless(x: u64, y: u64) -> u128 {
    (0..64).filter(|i| y >> i & 1 != 0).fold(0, |product, i| product ^ (x as u128) << i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_s_box_is_the_standards() {
        // FIPS 197, figure 7: its first row, and its last byte.
        assert_eq!(S[..8], [0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5]);
        assert_eq!((S[0x53], S[0xff]), (0xed, 0x16));
        assert!((0..256).all(|x| S_BACK[S[x] as usize] as usize == x));
    }
}
