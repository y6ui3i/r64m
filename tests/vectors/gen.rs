//! A case for each row of the instruction table (ADR 0022, point 4; R103): a small
//! static x86-64 program that runs the row's instruction over operands that break
//! things and over random ones, with a register and with memory, and reads back what
//! it stored, so that all it did is in a register, where a trace has it.
//!
//! The rows are read from what `r64m --rows` prints. The programs are the same every
//! time they are made: the operands come from a generator seeded by the row.
//!
//! This file is the test's (`tests/vectors.rs`) and `xtask`'s (`cargo xtask vectors`,
//! which takes each program's trace on the real machine): one text, in both.

/// A row as `r64m --rows` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// The opcode bytes before the instruction's own: `0f`, later `0f38` and `0f3a`.
    pub map: String,
    /// The mandatory prefix: 0 none, 1 66h, 2 F3h, 3 F2h.
    pub pp: u8,
    pub op: u8,
    /// The operands (`Ops` in `src/cpu/sse.rs`).
    pub ops: String,
    /// A byte follows the operands.
    pub byte: bool,
    /// The encodings the row has (`LEGACY` and the rest in `src/cpu/sse.rs`, added).
    pub enc: u8,
    pub name: String,
}

impl Row {
    /// The case's name, and its trace's: `v_0f_1_d4`.
    pub fn case(&self) -> String {
        format!("v_{}_{}_{:02x}", self.map, self.pp, self.op)
    }
}

/// The rows in what `r64m --rows` printed.
pub fn rows(text: &str) -> Vec<Row> {
    text.lines()
        .map(|line| {
            let mut f = line.splitn(7, ' ');
            let mut next = || f.next().unwrap_or_else(|| panic!("a row's line is short: {line}"));
            Row {
                map: next().to_string(),
                pp: next().parse().unwrap(),
                op: u8::from_str_radix(next(), 16).unwrap(),
                ops: next().to_string(),
                byte: next() == "1",
                enc: next().parse().unwrap(),
                name: next().to_string(),
            }
        })
        .collect()
}

/// How often each form of a row's instruction is tried; and how often for the
/// comparisons of strings, whose byte chooses among many ways.
const TRIALS: usize = 40;
const TRIALS_OF_STRINGS: usize = 120;
/// Where the program is loaded, as g64m's cases are: one segment that can be read,
/// written and run, 2 MB of it.
const BASE: u64 = 0x40_0000;
const TOP: u64 = 0x60_0000;
/// The data: for each trial 48 bytes at a multiple of 16, the first operand (A), the
/// second (B), and a word for a general register (G).
const DATA: u64 = BASE + 0x100;
const SLOT: usize = 48;

/// Words worth trying, as floats and as integers.
const NOTABLE: [u64; 20] = [
    0,
    0x8000_0000_0000_0000, // -0.0, the smallest integer
    0x7ff0_0000_0000_0000, // infinity
    0xfff0_0000_0000_0000,
    0x7ff8_0000_0000_0001, // a quiet NaN
    0x7ff4_0000_0000_0000, // a signalling one
    0x3ff0_0000_0000_0000, // 1.0
    0x0000_0000_0000_0001, // the smallest denormal
    0x7fc0_0000_7f80_0000, // singles: a quiet NaN, infinity
    0xff80_0000_7fa0_0000, // -infinity, a signalling NaN
    0x3f80_0000_bf80_0000, // 1.0, -1.0
    0x4f00_0000_cf00_0000, // 2^31, -2^31
    0xffff_ffff_ffff_ffff,
    0x7fff_ffff_ffff_ffff,
    0x7fff_8000_7f80_ff00, // the edges of words and bytes
    0x0001_ffff_0080_007f,
    0x41df_ffff_ffc0_0000, // 2147483647.0
    0xc1e0_0000_0000_0000, // -2147483648.0
    0x43e0_0000_0000_0000, // 2^63
    0x3fe0_0000_0000_0000, // 0.5, which rounding to an integer shows
];

/// The width of the floats a row works on, 32 or 64 bits, if its result or MXCSR's
/// flags depend on them as numbers (R116); nothing for a row that moves bits about.
fn floats(row: &Row) -> Option<u32> {
    let by_prefix = if row.pp == 0 || row.pp == 2 { 32 } else { 64 };
    match (row.map.as_str(), row.op) {
        ("0f", 0x51 | 0x58 | 0x59 | 0x5a | 0x5c..=0x5f | 0x2c..=0x2f | 0xc2) => Some(by_prefix),
        // Whole numbers to floats: any bits will do.
        ("0f", 0x2a) => None,
        ("0f", 0x5b) if row.pp != 0 => Some(32),
        ("0f", 0xe6) if row.pp != 2 => Some(64),
        // HADDPS, HSUBPS and ADDSUBPS are behind F2h.
        ("0f", 0x7c | 0x7d | 0xd0) => Some(if row.pp == 3 { 32 } else { 64 }),
        ("0f3a", 0x08 | 0x0a | 0x40 | 0x1d) => Some(32),
        ("0f3a", 0x09 | 0x0b | 0x41) => Some(64),
        _ => None,
    }
}

/// Does the row raise MXCSR's flags, so that its case sets MXCSR anew before each
/// trial? The rows of `floats`, and those from whole numbers and from 16 bits.
fn raises(row: &Row) -> bool {
    floats(row).is_some() || matches!((row.map.as_str(), row.op), ("0f", 0x2a | 0x5b | 0xe6) | ("0f38", 0x13))
}

/// The values MXCSR is given, in turn, before a trial of a row that `raises`: as a
/// new program has it most often; each other rounding; denormals as zeros;
/// results flushed to zero; both.
const MXCSRS: [u32; 8] = [0x1f80, 0x1f80, 0x3f80, 0x5f80, 0x7f80, 0x1fc0, 0x9f80, 0xbfc0];

/// xorshift64: the same numbers for the same seed, everywhere.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A word: one of the notable ones a third of the time.
    fn word(&mut self) -> u64 {
        if self.next() % 3 == 0 { NOTABLE[(self.next() % NOTABLE.len() as u64) as usize] } else { self.next() }
    }

    /// A float of `bits` bits (32 or 64) of some kind: a zero, a denormal, the
    /// smallest and the largest numbers, infinity, a quiet and a signalling
    /// not-number, a number about one, a small whole number and a half, any bits.
    fn float(&mut self, bits: u32) -> u64 {
        let (r, s) = (self.next(), self.next());
        let fraction = if bits == 32 { 23 } else { 52 };
        let top = (1u64 << (bits - 1 - fraction)) - 1;
        let mask = (1u64 << fraction) - 1;
        let any = s & mask;
        let sign = (r >> 60 & 1) << (bits - 1);
        sign | match r % 14 {
            0 => 0,
            1 => any.max(1),
            2 => 1 << fraction | any & 1,
            3 => (top - 1) << fraction | any,
            4 => top << fraction,
            5 => top << fraction | 1 << (fraction - 1) | any,
            6 => top << fraction | (any & (mask >> 1)).max(1),
            7 | 8 => (top / 2 + (s >> 56) % 5 - 2) << fraction | any,
            // A whole number of a few bits, or that and a half.
            9 | 10 => (top / 2 + 1 + (s >> 56) % 30) << fraction | (any >> (fraction - 6)) << (fraction - 6),
            11 => (2 + (s >> 56) % 40) << fraction | any,
            _ => s & if bits == 32 { 0xffff_ffff } else { !0 },
        }
    }

    /// A word of such floats: two of 32 bits, or one of 64.
    fn floats(&mut self, bits: u32) -> u64 {
        if bits == 32 { self.float(32) | self.float(32) << 32 } else { self.float(64) }
    }
}

/// The program's code as it is written, with the encodings the cases use: the
/// first operand's registers are XMM0 and RAX, the second's XMM1, what is read back
/// goes to XMM2 and RCX, and RSI is where the data is.
struct Code {
    bytes: Vec<u8>,
    row: Row,
    /// For a row that raises MXCSR's flags: where in the data the values are that
    /// MXCSR is given before each of the row's instructions, and which trial this
    /// is (it chooses among them).
    mxcsr: Option<usize>,
    trial: usize,
}

impl Code {
    /// An instruction behind 0Fh: prefix, REX.W if asked, the opcode, ModRM (and a
    /// displacement, for memory), and a byte if there is one.
    fn put(&mut self, pp: u8, wide: bool, map: &str, op: u8, modrm: &[u8], byte: Option<u8>) {
        match pp {
            1 => self.bytes.push(0x66),
            2 => self.bytes.push(0xf3),
            3 => self.bytes.push(0xf2),
            _ => {}
        }
        if wide {
            self.bytes.push(0x48);
        }
        for i in (0..map.len()).step_by(2) {
            self.bytes.push(u8::from_str_radix(&map[i..i + 2], 16).unwrap());
        }
        self.bytes.push(op);
        self.bytes.extend(modrm);
        self.bytes.extend(byte);
    }

    /// The row's instruction, its register field `reg` and its r/m as given.
    /// LDMXCSR of this trial's value, for a row that raises flags: MXCSR as it is to
    /// be, with no flag up, before the row's instruction.
    fn anew(&mut self) {
        if let Some(at) = self.mxcsr {
            self.bytes.extend([0x0f, 0xae]);
            let slot = at + 4 * (self.trial % MXCSRS.len());
            self.bytes.extend(mem(2, slot));
        }
    }

    fn row(&mut self, wide: bool, modrm: &[u8], byte: Option<u8>) {
        self.anew();
        let row = self.row.clone();
        self.put(row.pp, wide, &row.map, row.op, modrm, if row.byte { byte } else { None });
    }

    /// The row's instruction behind a VEX prefix: of three bytes if `three`, else of
    /// two; `long` for 256 bits; `v` the register in vvvv, if the row names one.
    /// `wide` is VEX.W, which only the prefix of three bytes has.
    fn row_vex(&mut self, three: bool, long: bool, wide: bool, v: Option<u8>, modrm: &[u8], byte: Option<u8>) {
        self.anew();
        let row = self.row.clone();
        // The register is written upside down; none is 1111b, which is register 0
        // upside down.
        let last = (wide as u8) << 7 | (!v.unwrap_or(0) & 15) << 3 | (long as u8) << 2 | row.pp;
        if three || wide || row.map != "0f" {
            // R, X and B not set (written upside down: ones), and the map's number.
            let map = match row.map.as_str() {
                "0f" => 1,
                "0f38" => 2,
                _ => 3,
            };
            self.bytes.extend([0xc4, 0xe0 | map, last]);
        } else {
            self.bytes.extend([0xc5, 0x80 | last]);
        }
        self.bytes.push(row.op);
        self.bytes.extend(modrm);
        self.bytes.extend(if row.byte { byte } else { None });
    }

    /// VMOVDQU to YMM register `y` from the 32 bytes of data at `at`.
    fn load_long(&mut self, y: u8, at: usize) {
        self.bytes.extend([0xc5, 0xfe, 0x6f]);
        self.bytes.extend(mem(y, at));
    }

    /// MOVDQU to XMM register `x` from the data at `at`.
    fn load(&mut self, x: u8, at: usize) {
        self.put(2, false, "0f", 0x6f, &mem(x, at), None);
    }

    /// MOVQ to MMX register `m` from the data at `at`.
    fn load_mm(&mut self, m: u8, at: usize) {
        self.bytes.extend([0x0f, 0x6f]);
        self.bytes.extend(mem(m, at));
    }

    /// MOVQ to RAX from MMX register `m`: a trace's line has no MMX registers, so a
    /// result in one is shown there.
    fn show_mm(&mut self, m: u8) {
        self.bytes.extend([0x48, 0x0f, 0x7e, 0xc0 | m << 3]);
    }

    /// MOV to general register `r` (RAX 0, RCX 1) from the data at `at`.
    fn load_general(&mut self, r: u8, at: usize) {
        self.bytes.extend([0x48, 0x8b]);
        self.bytes.extend(mem(r, at));
    }
}

/// ModRM for two registers.
fn regs(reg: u8, rm: u8) -> [u8; 1] {
    [0xc0 | reg << 3 | rm]
}

/// ModRM for a register and the memory at RSI + `at`.
fn mem(reg: u8, at: usize) -> Vec<u8> {
    let mut m = vec![0x80 | reg << 3 | 6];
    m.extend((at as u32).to_le_bytes());
    m
}

/// The row's program, or nothing for a row whose instruction is not of one form
/// (`Own`: held by a case written by hand).
pub fn program(row: &Row) -> Option<Vec<u8>> {
    if row.ops == "Own" {
        return None;
    }
    let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ (row.pp as u64) << 8 ^ row.op as u64 ^ (row.map.len() as u64) << 16);
    let strings = row.ops == "Str";
    let (floats, raises) = (floats(row), raises(row));
    let trials = if strings { TRIALS_OF_STRINGS } else { TRIALS };
    let mut data = Vec::with_capacity(trials * SLOT);
    for trial in 0..trials {
        for word in 0..SLOT / 8 {
            let mut w = match floats {
                // The operands of a row of floats are floats of its width, of every
                // kind; the last two words of a slot (a general register's, and a
                // mask's) as for any row.
                Some(bits) if word < 4 => random.floats(bits),
                _ => random.word(),
            };
            if strings {
                // Strings of a few values, so that elements are equal and ranges are
                // met, with zeros now and then; lengths about the strings' ends.
                const FEW: [u8; 8] = [0x61, 0x62, 0x63, 0x7f, 0x80, 0xff, 0x01, 0x00];
                let r = random.next();
                w = if word < 4 {
                    u64::from_le_bytes(std::array::from_fn(|i| FEW[(r >> (8 * i)) as usize % if trial % 3 == 0 { 7 } else { 8 }]))
                } else if trial % 8 == 7 {
                    r
                } else {
                    ((r % 37) as i64 - 18) as u64
                };
            }
            // A count for a shift, a small number, a quarter of the time: the second
            // operand's low word and the general register's.
            if trial % 4 == 3 && (word == 4 || (word == 2 && floats.is_none())) {
                w = random.next() % 70;
            }
            data.extend(w.to_le_bytes());
        }
    }
    // After the slots, for a row that raises flags: the values MXCSR is given.
    let mxcsrs = data.len();
    if raises {
        for m in MXCSRS {
            data.extend(m.to_le_bytes());
        }
    }
    let mut c = Code { bytes: Vec::new(), row: row.clone(), mxcsr: raises.then_some(mxcsrs), trial: 0 };
    // mov rsp, TOP - 100h; mov esi, DATA
    c.bytes.extend([0x48, 0xc7, 0xc4]);
    c.bytes.extend(((TOP - 0x100) as u32).to_le_bytes());
    c.bytes.push(0xbe);
    c.bytes.extend((DATA as u32).to_le_bytes());
    // The legacy forms, for a row that has one.
    for trial in 0..if row.enc & 1 != 0 { trials } else { 0 } {
        c.trial = trial;
        let (a, b, g) = (trial * SLOT, trial * SLOT + 16, trial * SLOT + 32);
        // The byte after the operands: any, and every third time a small one, where a
        // count of bytes or a predicate has its edges.
        let any = random.next();
        let byte = Some(if trial % 3 == 2 { (any % 40) as u8 } else { any as u8 });
        // With REX.W and without, where the instruction has a general operand.
        let wide = trial % 2 == 1;
        match row.ops.as_str() {
            // The first operand and the second, which is a register and then memory.
            "VW" | "VWs" | "VWd" | "VWw" => {
                c.load(0, a);
                c.load(1, b);
                c.row(false, &regs(0, 1), byte);
                c.load(0, a);
                c.row(false, &mem(0, b), byte);
            }
            "VM" | "VMd" => {
                c.load(0, a);
                c.row(false, &mem(0, b), byte);
            }
            // The same with XMM0 a third operand: what is in the slot's last
            // sixteen bytes. The first operand is then XMM2.
            "VW0" => {
                c.load(0, g);
                c.load(2, a);
                c.load(1, b);
                c.row(false, &regs(2, 1), byte);
                c.load(2, a);
                c.row(false, &mem(2, b), byte);
            }
            // A store: to a register, and to memory that is then read back.
            "WV" | "WVs" | "WVd" => {
                c.load(0, a);
                c.load(1, b);
                c.row(false, &regs(0, 1), byte);
                c.row(false, &mem(0, b), byte);
                c.load(2, b);
            }
            "MV" | "MVd" => {
                c.load(0, a);
                c.row(false, &mem(0, b), byte);
                c.load(2, b);
            }
            "VE" | "VEw" => {
                c.load(0, a);
                c.load_general(0, g);
                c.row(wide, &regs(0, 0), byte);
                c.load(0, a);
                c.row(wide, &mem(0, g), byte);
            }
            "EV" => {
                c.load(0, a);
                c.load_general(0, g);
                c.row(wide, &regs(0, 0), byte);
                c.row(wide, &mem(0, b), byte);
                c.load_general(1, b);
            }
            "GWs" | "GWd" => {
                c.load(1, b);
                c.load_general(0, g);
                c.row(wide, &regs(0, 1), byte);
                c.row(wide, &mem(0, b), byte);
            }
            "GU" => {
                c.load(1, b);
                c.load_general(0, g);
                c.row(false, &regs(0, 1), byte);
            }
            "VU" => {
                // MASKMOVDQU: lea rdi, [rsi + b]; the mask is what was there.
                c.bytes.extend([0x48, 0x8d]);
                c.bytes.extend(mem(7, b));
                c.load(0, a);
                c.load(1, b);
                c.row(false, &regs(0, 1), byte);
                c.load(2, b);
            }
            "MG" => {
                c.load_general(0, g);
                c.row(wide, &mem(0, b), byte);
                c.load(2, b);
            }
            "U" => {
                // Each kind the opcode has in ModRM's middle field; a count that is
                // small half the time.
                let kinds: &[u8] = if row.op == 0x73 { &[2, 3, 6, 7] } else { &[2, 4, 6] };
                let count = if trial % 2 == 0 { byte.map(|n| n % 70) } else { byte };
                for &kind in kinds {
                    c.load(1, b);
                    c.row(false, &regs(kind, 1), count);
                }
            }
            "Str" => {
                // RAX and RDX the lengths; XMM2 the first string, XMM1 or memory the
                // second; any byte.
                c.load_general(0, g);
                c.load_general(2, g + 8);
                c.load(2, a);
                c.load(1, b);
                c.row(wide, &regs(2, 1), Some(any as u8));
                c.row(wide, &mem(2, b), Some(any as u8));
            }
            "GE" => {
                // The sum in RAX, the operand in RCX and then in memory; with REX.W,
                // with 66h, and with neither.
                let (wide, small) = (trial % 4 == 1, trial % 4 == 2);
                for form in 0..2 {
                    c.load_general(0, g);
                    c.load_general(1, b);
                    if small {
                        c.bytes.push(0x66);
                    }
                    c.row(wide, &if form == 0 { regs(0, 1).to_vec() } else { mem(0, b) }, byte);
                }
            }
            // With MMX registers (R118): as the rows of XMM registers above, a
            // result in an MMX register shown in RAX.
            "PQ" => {
                c.load_mm(0, a);
                c.load_mm(1, b);
                c.row(false, &regs(0, 1), byte);
                c.show_mm(0);
                c.load_mm(0, a);
                c.row(false, &mem(0, b), byte);
                c.show_mm(0);
            }
            "QP" => {
                c.load_mm(0, a);
                c.load_mm(1, b);
                c.row(false, &regs(0, 1), byte);
                c.show_mm(1);
                c.row(false, &mem(0, b), byte);
                c.load_general(1, b);
            }
            "MP" => {
                c.load_mm(0, a);
                c.row(false, &mem(0, b), byte);
                c.load_general(1, b);
            }
            "PE" | "PEw" => {
                c.load_mm(0, a);
                c.load_general(0, g);
                c.row(wide, &regs(0, 0), byte);
                c.show_mm(0);
                c.load_mm(0, a);
                c.row(wide, &mem(0, g), byte);
                c.show_mm(0);
            }
            "EP" => {
                c.load_mm(0, a);
                c.load_general(0, g);
                c.row(wide, &regs(0, 0), byte);
                c.row(wide, &mem(0, b), byte);
                c.load_general(1, b);
            }
            "GN" => {
                c.load_mm(1, b);
                c.load_general(0, g);
                c.row(wide, &regs(0, 1), byte);
            }
            "PN" => {
                // MASKMOVQ: lea rdi, [rsi + b]; the mask is what was there.
                c.bytes.extend([0x48, 0x8d]);
                c.bytes.extend(mem(7, b));
                c.load_mm(0, a);
                c.load_mm(1, b);
                c.row(false, &regs(0, 1), byte);
                c.load_general(1, b);
            }
            "N" => {
                let kinds: &[u8] = if row.op == 0x73 { &[2, 6] } else { &[2, 4, 6] };
                let count = if trial % 2 == 0 { byte.map(|n| n % 70) } else { byte };
                for &kind in kinds {
                    c.load_mm(1, b);
                    c.row(false, &regs(kind, 1), count);
                    c.show_mm(1);
                }
            }
            "PW" | "PWd" => {
                c.load(1, b);
                c.row(false, &regs(0, 1), byte);
                c.show_mm(0);
                c.row(false, &mem(3, b), byte);
                c.show_mm(3);
            }
            "VQ" => {
                c.load(0, a);
                c.load_mm(1, b);
                c.row(false, &regs(0, 1), byte);
                c.load(0, a);
                c.row(false, &mem(0, b), byte);
            }
            "VN" => {
                c.load(0, a);
                c.load_mm(1, b);
                c.row(false, &regs(0, 1), byte);
            }
            "PU" => {
                c.load(1, b);
                c.row(false, &regs(0, 1), byte);
                c.show_mm(0);
            }
            "Own" => return None,
            other => panic!("{}: no case is written for the operands {other}", row.name),
        }
    }
    // The VEX forms, if the row has any: every other trial's slot is a multiple of
    // 32 bytes, and from there the first operand's 32 bytes, the first source's (for
    // a row that names one in vvvv) and the second operand's follow. Every register
    // the instruction touches has its upper half not zero before.
    const X: u8 = 2;
    const Y: u8 = 4;
    const N: u8 = 8;
    const LIG: u8 = 16;
    const NR: u8 = 32;
    if row.enc & (X | Y) != 0 {
        // The rows whose general operand is 64 bits wide with W: tried with it and
        // without. The comparisons of strings too, to see what W is to them there.
        let takes_w = strings || matches!((row.map.as_str(), row.op), ("0f", 0x2a | 0x2c | 0x2d | 0x6e | 0x7e) | ("0f3a", 0x16 | 0x22));
        for trial in (0..TRIALS - 2).step_by(2) {
            // (Every other trial: so half as often, that MXCSR's values all come up.)
            c.trial = trial / 2;
            let (a, first, b) = (trial * SLOT, trial * SLOT + 32, trial * SLOT + 64);
            // The general operand's word: the first of the first source's.
            let g = first;
            let any = random.next();
            let byte = Some(if trial % 3 == 2 { (any % 40) as u8 } else { any as u8 });
            // The register in vvvv: for a row that names its first source there,
            // always or only between registers.
            let named = |between_registers: bool| (row.enc & N != 0 || (row.enc & NR != 0 && between_registers)).then_some(3);
            let three = trial % 4 == 2;
            let wide = takes_w && trial % 8 >= 4;
            for long in [false, true] {
                // The longer form where the row has it; and for a scalar row, which
                // does not look at the length, with the length's bit set too.
                if long && row.enc & (Y | LIG) == 0 || !long && row.enc & X == 0 {
                    continue;
                }
                match row.ops.as_str() {
                    "VW" | "VWs" | "VWd" | "VWw" => {
                        c.load_long(0, a);
                        c.load_long(1, b);
                        c.load_long(3, first);
                        c.row_vex(three, long, wide, named(true), &regs(0, 1), byte);
                        c.load_long(0, a);
                        c.row_vex(three, long, wide, named(false), &mem(0, b), byte);
                    }
                    "VM" | "VMd" => {
                        c.load_long(0, a);
                        c.load_long(3, first);
                        c.row_vex(three, long, wide, named(false), &mem(0, b), byte);
                    }
                    // A fourth register, YMM4, named in the byte's high half.
                    "VW4" => {
                        c.load_long(0, a);
                        c.load_long(1, b);
                        c.load_long(3, first);
                        c.load_long(4, a + 16);
                        let fourth = Some(4 << 4 | any as u8 & 15);
                        c.row_vex(three, long, wide, named(true), &regs(0, 1), fourth);
                        c.load_long(0, a);
                        c.row_vex(three, long, wide, named(false), &mem(0, b), fourth);
                    }
                    "WV" | "WVs" | "WVd" => {
                        c.load_long(0, a);
                        c.load_long(1, b);
                        c.load_long(3, first);
                        c.row_vex(three, long, wide, named(true), &regs(0, 1), byte);
                        c.row_vex(three, long, wide, named(false), &mem(0, b), byte);
                        c.load_long(2, b);
                    }
                    "MV" | "MVd" => {
                        c.load_long(0, a);
                        c.load_long(3, first);
                        c.row_vex(three, long, wide, named(false), &mem(0, b), byte);
                        c.load_long(2, b);
                    }
                    "VE" | "VEw" => {
                        c.load_long(0, a);
                        c.load_long(3, first);
                        c.load_general(0, g);
                        c.row_vex(three, long, wide, named(true), &regs(0, 0), byte);
                        c.load_long(0, a);
                        c.row_vex(three, long, wide, named(false), &mem(0, g), byte);
                    }
                    "EV" => {
                        c.load_long(0, a);
                        c.load_general(0, g);
                        c.row_vex(three, long, wide, named(true), &regs(0, 0), byte);
                        c.row_vex(three, long, wide, named(false), &mem(0, b), byte);
                        c.load_general(1, b);
                    }
                    "GWs" | "GWd" => {
                        c.load_long(1, b);
                        c.load_general(0, g);
                        c.row_vex(three, long, wide, named(true), &regs(0, 1), byte);
                        c.row_vex(three, long, wide, named(false), &mem(0, b), byte);
                    }
                    "GU" => {
                        c.load_long(1, b);
                        c.load_general(0, g);
                        c.row_vex(three, long, wide, named(true), &regs(0, 1), byte);
                    }
                    "VU" => {
                        c.bytes.extend([0x48, 0x8d]);
                        c.bytes.extend(mem(7, b));
                        c.load_long(0, a);
                        c.load_long(1, b);
                        c.row_vex(three, long, wide, named(true), &regs(0, 1), byte);
                        c.load_long(2, b);
                    }
                    "U" => {
                        // The result goes to the register in vvvv.
                        let kinds: &[u8] = if row.op == 0x73 { &[2, 3, 6, 7] } else { &[2, 4, 6] };
                        let count = if trial % 4 == 0 { byte.map(|n| n % 70) } else { byte };
                        for &kind in kinds {
                            c.load_long(1, b);
                            c.load_long(3, first);
                            c.row_vex(three, long, wide, named(true), &regs(kind, 1), count);
                        }
                    }
                    "Str" => {
                        c.load_general(0, g);
                        c.load_general(2, g + 8);
                        c.load_long(0, first);
                        c.load_long(2, a);
                        c.load_long(1, b);
                        c.row_vex(three, long, wide, named(true), &regs(2, 1), Some(any as u8));
                        c.row_vex(three, long, wide, named(false), &mem(2, b), Some(any as u8));
                    }
                    // Group 15 behind VEX is in the cases that are not made from rows.
                    "Own" => {}
                    other => panic!("{}: no VEX case is written for the operands {other}", row.name),
                }
            }
            // And the legacy form on registers whose upper halves are not zero: it
            // leaves them. (Where the form is of two XMM registers.)
            if row.enc & 1 != 0 && matches!(row.ops.as_str(), "VW" | "VWs" | "VWd" | "VWw" | "WV" | "WVs" | "WVd") {
                c.load_long(0, a);
                c.load_long(1, b);
                c.row(false, &regs(0, 1), byte);
            }
        }
    }
    // mov eax, 60; xor edi, edi; syscall
    c.bytes.extend([0xb8, 60, 0, 0, 0, 0x31, 0xff, 0x0f, 0x05]);

    Some(file(data, c.bytes))
}

/// The file: the ELF header, one program header, the data at 100h, the code.
fn file(data: Vec<u8>, code: Vec<u8>) -> Vec<u8> {
    let entry = DATA + data.len() as u64;
    let size = 0x100 + data.len() + code.len();
    let mut file = Vec::with_capacity(size);
    file.extend([0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    file.extend([2, 0, 62, 0, 1, 0, 0, 0]); // an executable, x86-64
    file.extend(entry.to_le_bytes());
    file.extend(64u64.to_le_bytes()); // the program header's place
    file.extend([0u8; 12]);
    file.extend([64, 0, 56, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
    file.extend([1, 0, 0, 0, 7, 0, 0, 0]); // loaded; read, write, execute
    file.extend(0u64.to_le_bytes());
    file.extend(BASE.to_le_bytes());
    file.extend(BASE.to_le_bytes());
    file.extend((size as u64).to_le_bytes());
    file.extend((TOP - BASE).to_le_bytes());
    file.extend(0x1000u64.to_le_bytes());
    file.resize(0x100, 0);
    file.extend(data);
    file.extend(code);
    file
}


/// A case that is not made from a row of the table: for an instruction the table
/// does not hold (R108).
pub struct Other {
    /// The case's name, and its trace's.
    pub name: &'static str,
    pub what: &'static str,
    pub program: Vec<u8>,
}

/// The first instructions of every program: mov rsp, TOP - 100h; mov esi, DATA.
fn begun() -> Vec<u8> {
    let mut code = vec![0x48, 0xc7, 0xc4];
    code.extend(((TOP - 0x100) as u32).to_le_bytes());
    code.push(0xbe);
    code.extend((DATA as u32).to_le_bytes());
    code
}

/// And the last: mov eax, 60; xor edi, edi; syscall.
const ENDED: [u8; 9] = [0xb8, 60, 0, 0, 0, 0x31, 0xff, 0x0f, 0x05];

/// MOV to general register `r` (0 to 15) from the data at `at`.
fn general(code: &mut Vec<u8>, r: u8, at: usize) {
    code.extend([0x48 | (r >> 3) << 2, 0x8b]);
    code.extend(mem(r & 7, at));
}

/// CMPXCHG16B (`wide`) or CMPXCHG8B: the memory equal to RDX:RAX, half equal, and
/// not; with LOCK and without; every fourth time with all six flags set before, of
/// which only ZF is the instruction's. What is in memory after is read back.
fn exchange(wide: bool) -> Vec<u8> {
    let mut random = Random(if wide { 0x16b } else { 0x8b });
    let mut data = Vec::new();
    let mut code = begun();
    for trial in 0..TRIALS {
        for _ in 0..SLOT / 8 {
            data.extend(random.word().to_le_bytes());
        }
        let (a, b, g) = (trial * SLOT, trial * SLOT + 16, trial * SLOT + 32);
        // The halves of what is compared: the memory's own, or other words. For
        // eight bytes the halves are the two doubles of one word.
        let (low, high) = match trial % 4 {
            0 | 2 => (a, a + 8),
            1 => (a, g + 8),
            _ => (g, g + 8),
        };
        if wide {
            general(&mut code, 0, low);
            general(&mut code, 2, high);
            general(&mut code, 3, b);
            general(&mut code, 1, b + 8);
        } else {
            // mov eax, [low]; mov edx, [high's upper half or other]; mov ebx, ecx
            code.push(0x8b);
            code.extend(mem(0, low));
            code.push(0x8b);
            code.extend(mem(2, if high == a + 8 { a + 4 } else { high }));
            code.push(0x8b);
            code.extend(mem(3, b));
            code.push(0x8b);
            code.extend(mem(1, b + 4));
        }
        if trial % 4 == 3 {
            // push 8D5h; popfq
            code.extend([0x68, 0xd5, 0x08, 0, 0, 0x9d]);
        }
        if trial % 3 == 0 {
            code.push(0xf0);
        }
        if wide {
            code.push(0x48);
        }
        code.extend([0x0f, 0xc7]);
        code.extend(mem(1, a));
        general(&mut code, 8, a);
        general(&mut code, 9, a + 8);
    }
    code.extend(ENDED);
    file(data, code)
}

/// FISTTP: a double loaded onto the x87's stack and stored as an integer of 16, 32
/// and 64 bits, cut off, and each read back: numbers that fit and that do not, and
/// what is not a number.
fn fisttp() -> Vec<u8> {
    let mut random = Random(0xf157);
    let mut data = Vec::new();
    let mut code = begun();
    for trial in 0..2 * TRIALS {
        let r = random.next();
        // A notable word; or a whole number of up to 64 bits over a power of two, so
        // that sizes about every width's edge come with fractions.
        let value = if trial % 4 == 0 { random.word() } else { ((r as i64 >> (r % 60)) as f64 / (1u64 << (random.next() % 12)) as f64).to_bits() };
        data.extend(value.to_le_bytes());
        for _ in 1..SLOT / 8 {
            data.extend(random.next().to_le_bytes());
        }
        let (a, b) = (trial * SLOT, trial * SLOT + 16);
        for store in [0xdfu8, 0xdb, 0xdd] {
            // fld qword [a]; fisttp [b]; mov rax, [b]
            code.push(0xdd);
            code.extend(mem(0, a));
            code.push(store);
            code.extend(mem(1, b));
            general(&mut code, 0, b);
        }
    }
    code.extend(ENDED);
    file(data, code)
}

/// LDMXCSR and STMXCSR, and the same behind VEX: MXCSR loaded with each rounding
/// and with the two bits that change what a denormal is, and stored again.
fn mxcsr() -> Vec<u8> {
    let values: [u32; 6] = [0x1f80, 0x3f80, 0x5f80, 0x7f80, 0x9fc0, 0x1f80];
    let mut data = Vec::new();
    let mut code = begun();
    for (i, value) in values.into_iter().enumerate() {
        data.extend(value.to_le_bytes());
        data.extend([0x5a; 28]);
        let (from, to) = (32 * i, 32 * i + 16);
        for vex in [false, true] {
            for field in [2u8, 3] {
                // ldmxcsr [from]; stmxcsr [to]
                code.extend(if vex { &[0xc5, 0xf8, 0xae][..] } else { &[0x0f, 0xae][..] });
                code.extend(mem(field, if field == 2 { from } else { to }));
            }
            general(&mut code, 0, to);
        }
    }
    code.extend(ENDED);
    file(data, code)
}

/// VZEROUPPER and VZEROALL: every register filled, upper half and all, before each.
fn vzero() -> Vec<u8> {
    let mut random = Random(0x77);
    let mut data = Vec::new();
    for _ in 0..16 * 4 {
        data.extend(random.next().to_le_bytes());
    }
    let mut code = begun();
    for zero in [0xf8u8, 0xfc] {
        for y in 0..16u8 {
            // vmovdqu ymm, [rsi + 32 * y]: the register's top bit is VEX's R, written
            // upside down.
            code.extend([0xc5, if y < 8 { 0xfe } else { 0x7e }, 0x6f]);
            code.extend(mem(y & 7, 32 * y as usize));
        }
        code.extend([0xc5, zero, 0x77]);
    }
    code.extend(ENDED);
    file(data, code)
}

/// XGETBV, XSAVE, XSAVEOPT and XRSTOR (R114): what a save says is in use and what it
/// writes, as the state goes from a program's first to registers written, zeroed,
/// and restored; each area read back a word at a time.
fn xsave() -> Vec<u8> {
    // The data: 4 KB. Areas of 1024 bytes at 0, 1024 and 2048, each filled with 5Ah
    // so that what a save leaves alone is seen; operands from 3072.
    let mut data = vec![0x5au8; 3072];
    let mut random = Random(0x5a7e);
    for _ in 0..64 {
        data.extend(random.next().to_le_bytes());
    }
    let operands = 3072;
    // And at 4096 an area that holds a new program's state and nothing else: every
    // register zero. Its header's first byte is written by the program.
    let blank = 4096;
    data.resize(blank + 1024, 0);
    data[blank..blank + 2].copy_from_slice(&0x037fu16.to_le_bytes());
    data[blank + 24..blank + 28].copy_from_slice(&0x1f80u32.to_le_bytes());
    // An area to restore from, at 2048: FXSAVE's part as a new program has it (the
    // x87's control word 37Fh, MXCSR 1F80h), XMM0 and XMM1, the header, and the
    // upper halves of YMM0 and YMM1.
    for b in data[2048..3072].iter_mut() {
        *b = 0;
    }
    data[2048..2050].copy_from_slice(&0x037fu16.to_le_bytes());
    data[2048 + 24..2048 + 28].copy_from_slice(&0x1f80u32.to_le_bytes());
    for i in 0..32 {
        data[2048 + 160 + i] = 0xa0 + i as u8;
        data[2048 + 576 + i] = 0xc0 + i as u8;
    }
    let mut code = begun();
    // mov eax, low; mov edx, high: the components asked for.
    let asked = |code: &mut Vec<u8>, mask: u32| {
        code.push(0xb8);
        code.extend(mask.to_le_bytes());
        code.extend([0x31, 0xd2]);
    };
    // XSAVE (/4), XRSTOR (/5), XSAVEOPT (/6) at the data's `at`.
    let state = |code: &mut Vec<u8>, field: u8, at: usize| {
        code.extend([0x0f, 0xae]);
        code.extend(mem(field, at));
    };
    // The words of an area that say what was written: the x87's control and status
    // words (as 32 bits: the bytes after hold what r64m does not keep), MXCSR and
    // its mask, the first x87 register, XMM0 and XMM1, a word of the part no save
    // writes, the header's first two words, the upper halves of YMM0 and YMM1, and
    // the word after the area.
    let read = |code: &mut Vec<u8>, area: usize| {
        code.push(0x8b);
        code.extend(mem(0, area));
        for at in [24, 32, 160, 168, 176, 464, 512, 520, 576, 584, 592, 832] {
            general(code, 0, area + at);
        }
    };
    let save_and_read = |code: &mut Vec<u8>, field: u8, mask: u32, area: usize| {
        asked(code, mask);
        state(code, field, area);
        read(code, area);
    };
    // 1. As the program starts. XCR0 first: xor ecx, ecx; xgetbv.
    code.extend([0x31, 0xc9, 0x0f, 0x01, 0xd0]);
    save_and_read(&mut code, 4, 7, 0);
    // 2. An XMM register written: movdqu xmm0, [operands].
    code.extend([0xf3, 0x0f, 0x6f]);
    code.extend(mem(0, operands));
    save_and_read(&mut code, 4, 7, 0);
    // 3. An upper half written: vmovdqu ymm1, [operands + 32].
    code.extend([0xc5, 0xfe, 0x6f]);
    code.extend(mem(1, operands + 32));
    save_and_read(&mut code, 4, 7, 0);
    // 4. Each component asked for alone, into an area that is still all 5Ah; and
    // none.
    for (mask, area) in [(2, 1024), (4, 1024 + 0), (1, 1024), (0, 1024)] {
        // The area made 5Ah again: rep stosb of 1024 bytes.
        code.extend([0x48, 0x8d]);
        code.extend(mem(7, area)); // lea rdi, [rsi + area]
        code.extend([0xb9, 0x00, 0x04, 0, 0, 0xb0, 0x5a, 0xf3, 0xaa]); // mov ecx, 1024; mov al, 5Ah; rep stosb
        save_and_read(&mut code, 4, mask, area);
    }
    // 5. MXCSR changed, then the upper halves alone asked for: ldmxcsr [operands + 96]
    // would need a value that is one; the word 3F80h is put there by the program.
    code.extend([0xc7, 0x86]);
    code.extend(((operands + 96) as u32).to_le_bytes());
    code.extend(0x3f80u32.to_le_bytes()); // mov dword [rsi + operands + 96], 3F80h
    state(&mut code, 2, operands + 96); // ldmxcsr
    save_and_read(&mut code, 4, 4, 0);
    save_and_read(&mut code, 4, 2, 0);
    // 6. The upper halves zeroed: vzeroupper.
    code.extend([0xc5, 0xf8, 0x77]);
    save_and_read(&mut code, 4, 7, 0);
    // 7. The XMM registers zeroed: pxor xmm0, xmm0 (the others were never written).
    code.extend([0x66, 0x0f, 0xef, 0xc0]);
    save_and_read(&mut code, 4, 7, 0);
    // 8. The x87 used: fld1; and put back: fninit.
    code.extend([0xd9, 0xe8]);
    save_and_read(&mut code, 4, 7, 0);
    code.extend([0xdb, 0xe3]);
    save_and_read(&mut code, 4, 7, 0);
    // 9. Restored from the area at 2048 with each header in turn: the bits of
    // XSTATE_BV 7, 6, 2, 4, 0; asked for 7, and for the last 6. After each, a save.
    for (bits, mask) in [(7u8, 7), (6, 7), (2, 7), (4, 7), (0, 6), (7, 2), (7, 4)] {
        code.extend([0xc6, 0x86]);
        code.extend(((2048 + 512) as u32).to_le_bytes());
        code.push(bits); // mov byte [rsi + 2048 + 512], bits
        // Something in the registers first, to see what a restore leaves:
        // vmovdqu ymm0, [operands + 64]; vmovdqu ymm1, [operands + 128].
        code.extend([0xc5, 0xfe, 0x6f]);
        code.extend(mem(0, operands + 64));
        code.extend([0xc5, 0xfe, 0x6f]);
        code.extend(mem(1, operands + 128));
        asked(&mut code, mask);
        state(&mut code, 5, 2048);
        save_and_read(&mut code, 4, 7, 0);
    }
    // 10. XSAVEOPT, into the other area.
    save_and_read(&mut code, 6, 7, 1024);
    // 11. What "in use" follows, each from a state made new again (a restore of
    // every component from the blank area with no bit set in its header).
    let made_new = |code: &mut Vec<u8>| {
        code.extend([0xc6, 0x86]);
        code.extend(((blank + 512) as u32).to_le_bytes());
        code.push(0);
        asked(code, 7);
        state(code, 5, blank);
    };
    made_new(&mut code);
    save_and_read(&mut code, 4, 7, 0);
    // The x87 put back where it is already: fninit. And an instruction of its that
    // changes nothing: fnop.
    code.extend([0xdb, 0xe3]);
    save_and_read(&mut code, 4, 7, 0);
    made_new(&mut code);
    code.extend([0xd9, 0xd0]);
    save_and_read(&mut code, 4, 7, 0);
    // An XMM register written and zeroed again: movdqu xmm0, [operands]; pxor xmm0, xmm0.
    made_new(&mut code);
    code.extend([0xf3, 0x0f, 0x6f]);
    code.extend(mem(0, operands));
    code.extend([0x66, 0x0f, 0xef, 0xc0]);
    save_and_read(&mut code, 4, 7, 0);
    // An upper half written, and the whole register zeroed by an instruction of
    // 128 bits behind VEX: vmovdqu ymm0, [operands]; vpxor xmm0, xmm0, xmm0.
    made_new(&mut code);
    code.extend([0xc5, 0xfe, 0x6f]);
    code.extend(mem(0, operands));
    code.extend([0xc5, 0xf9, 0xef, 0xc0]);
    save_and_read(&mut code, 4, 7, 0);
    // MXCSR alone not as a new program has it.
    made_new(&mut code);
    state(&mut code, 2, operands + 96);
    save_and_read(&mut code, 4, 7, 0);
    // Every component restored from the blank area with its bit set: the values of
    // a new program, loaded.
    code.extend([0xc6, 0x86]);
    code.extend(((blank + 512) as u32).to_le_bytes());
    code.push(7);
    asked(&mut code, 7);
    state(&mut code, 5, blank);
    save_and_read(&mut code, 4, 7, 0);
    // And the same after the legacy restore of the x87 and SSE: fxrstor [blank].
    made_new(&mut code);
    state(&mut code, 1, blank);
    save_and_read(&mut code, 4, 7, 0);
    // 12. Which instructions mark a component as in use, each from a state made
    // new: the bytes of one or two instructions, then a save.
    let probes: [&[u8]; 16] = [
        &[0x66, 0x0f, 0xef, 0xc0],                   // pxor xmm0, xmm0: a zero written to a zero
        &[0x0f, 0x2f, 0xc1],                         // comiss xmm0, xmm1: registers read alone
        &[0x66, 0x0f, 0x7e, 0xc0],                   // movd eax, xmm0: read to a general register
        &[0xf3, 0x0f, 0x7f, 0x86, 0, 4, 0, 0],       // movdqu [rsi + 1024], xmm0: read to memory
        &[0xc5, 0xf9, 0xef, 0xc0],                   // vpxor xmm0, xmm0, xmm0: 128 bits behind VEX
        &[0xc5, 0xfd, 0xef, 0xc0],                   // vpxor ymm0, ymm0, ymm0 would be AVX2's: vxorpd ymm0, ymm0, ymm0 is below
        &[0xc5, 0xfd, 0x57, 0xc0],                   // vxorpd ymm0, ymm0, ymm0: 256 bits of zero
        &[0xc5, 0xfc, 0x2e, 0xc1],                   // vucomiss with the length's bit: read alone, behind VEX
        &[0xc5, 0xf8, 0x77],                         // vzeroupper
        &[0xc5, 0xfc, 0x77],                         // vzeroall
        &[0x0f, 0xae, 0x9e, 0x60, 0x0c, 0, 0],       // stmxcsr [rsi + operands + 96]
        &[0x9b],                                     // fwait
        &[0xc5, 0xfe, 0x6f, 0x86, 0, 0x0c, 0, 0, 0xc5, 0xf8, 0x77], // vmovdqu ymm0, [operands]; vzeroupper
        &[0xc5, 0xfe, 0x6f, 0x86, 0, 0x0c, 0, 0, 0xc5, 0xfc, 0x77], // vmovdqu ymm0, [operands]; vzeroall
        &[0xf3, 0x0f, 0x6f, 0x86, 0, 0x0c, 0, 0, 0xc5, 0xfc, 0x77], // movdqu xmm0, [operands]; vzeroall
        &[0x0f, 0xae, 0x96, 0x18, 0x10, 0, 0],       // ldmxcsr [rsi + blank + 24]: the value it has already
    ];
    for (i, probe) in probes.into_iter().enumerate() {
        // The sixth is AVX2's and would end the program on an Ivy Bridge: left out.
        if i == 5 {
            continue;
        }
        made_new(&mut code);
        code.extend(probe);
        save_and_read(&mut code, 4, 7, 0);
    }
    let more: [&[u8]; 5] = [
        &[0x0f, 0xae, 0x86, 0, 4, 0, 0],             // fxsave [rsi + 1024]
        &[0xc4, 0xe2, 0x7d, 0x0e, 0xc0],             // vtestps ymm0, ymm0: 256 bits read alone
        &[0xc5, 0xfe, 0x7f, 0x86, 0, 4, 0, 0],       // vmovdqu [rsi + 1024], ymm0: 256 bits read to memory
        &[0xc4, 0xe3, 0x7d, 0x19, 0xc1, 0x01],       // vextractf128 xmm1, ymm0, 1
        &[0x0f, 0xae, 0xf8],                         // sfence
    ];
    for probe in more {
        made_new(&mut code);
        code.extend(probe);
        save_and_read(&mut code, 4, 7, 0);
    }
    // The rows of general registers alone: crc32 eax, ecx; movnti [rsi + 1024], eax.
    for probe in [&[0xf2, 0x0f, 0x38, 0xf1, 0xc1][..], &[0x0f, 0xc3, 0x86, 0, 4, 0, 0][..]] {
        made_new(&mut code);
        code.extend(probe);
        save_and_read(&mut code, 4, 7, 0);
    }
    // And an upper half in use, then that component alone made new: asked for 4,
    // no bit set.
    made_new(&mut code);
    code.extend([0xc5, 0xfe, 0x6f]);
    code.extend(mem(0, operands));
    code.extend([0xc6, 0x86]);
    code.extend(((blank + 512) as u32).to_le_bytes());
    code.push(0);
    asked(&mut code, 4);
    state(&mut code, 5, blank);
    save_and_read(&mut code, 4, 7, 0);
    // 13. XSAVEOPT to another area than the one last restored from writes every
    // part in use: every part put in use, saved, restored from the area at 0, three
    // words of the area at 1024 written over (the first x87 register, XMM0, the
    // upper half of YMM0), and XSAVEOPT there.
    //
    // (To the same area an Ivy Bridge leaves out the parts no instruction has
    // touched since the restore: seen on hal, R114. Whether it does depends on what
    // the kernel did in between, which a program does not see; r64m always writes,
    // and no case is made of it.)
    let mark = |code: &mut Vec<u8>, area: usize| {
        for at in [32, 160, 576] {
            // mov qword [rsi + area + at], 77777777h
            code.extend([0x48, 0xc7, 0x86]);
            code.extend(((area + at) as u32).to_le_bytes());
            code.extend(0x7777_7777u32.to_le_bytes());
        }
    };
    // The header of an area a restore is to be made from holds nothing but what a
    // save writes: its first three words zeroed (they are 5Ah from the beginning,
    // and a save writes three bits of them).
    let cleared = |code: &mut Vec<u8>, area: usize| {
        for at in [512, 520, 528] {
            code.extend([0x48, 0xc7, 0x86]);
            code.extend(((area + at) as u32).to_le_bytes());
            code.extend(0u32.to_le_bytes());
        }
    };
    made_new(&mut code);
    code.extend([0xc5, 0xfe, 0x6f]);
    code.extend(mem(0, operands));
    code.extend([0xd9, 0xe8]);
    cleared(&mut code, 0);
    save_and_read(&mut code, 4, 7, 0);
    asked(&mut code, 7);
    state(&mut code, 5, 0);
    mark(&mut code, 1024);
    save_and_read(&mut code, 6, 7, 1024);
    code.extend(ENDED);
    file(data, code)
}

/// FSGSBASE's four (R117): each base read as a new program has it, written from a
/// register and read back, with REX.W and without, and memory read through it.
fn fsgsbase() -> Vec<u8> {
    let mut random = Random(0xf5b);
    let mut data = Vec::new();
    for _ in 0..32 {
        data.extend(random.next().to_le_bytes());
    }
    let mut code = begun();
    // The instruction: F3 [48] 0F AE, ModRM with the field and the register.
    let base = |code: &mut Vec<u8>, wide: bool, field: u8, register: u8| {
        code.push(0xf3);
        if wide {
            code.push(0x48);
        }
        code.extend([0x0f, 0xae, 0xc0 | field << 3 | register]);
    };
    for segment in 0..2u8 {
        // As the program begins: to RCX.
        base(&mut code, true, segment, 1);
        for at in [64u32, 128, 8] {
            // mov rax, DATA + at, with its upper half made not zero by an OR that the
            // 32-bit form is to drop: mov rax, imm64.
            code.extend([0x48, 0xb8]);
            code.extend((DATA + at as u64).to_le_bytes());
            base(&mut code, true, 2 + segment, 0);
            base(&mut code, true, segment, 1);
            base(&mut code, false, segment, 2);
            // mov rbx, fs:[0] or gs:[0]
            code.extend([0x64 + segment, 0x48, 0x8b, 0x1c, 0x25, 0, 0, 0, 0]);
            // The 32-bit form from a register whose upper half is not zero: mov rax,
            // 5A5A5A5A00000000h + DATA + at + 16.
            code.extend([0x48, 0xb8]);
            code.extend((0x5a5a_5a5a_0000_0000 + DATA + at as u64 + 16).to_le_bytes());
            base(&mut code, false, 2 + segment, 0);
            base(&mut code, true, segment, 1);
            code.extend([0x64 + segment, 0x48, 0x8b, 0x1c, 0x25, 0, 0, 0, 0]);
        }
    }
    code.extend(ENDED);
    file(data, code)
}

/// MMX registers and the x87 whose registers they are (R118): what FXSAVE says of
/// the x87 (its control and status words, its tags, each register's fraction and
/// exponent) after an MMX instruction of each kind and after EMMS, and what XSAVE
/// says is in use.
fn mmx(emms_first: bool) -> Vec<u8> {
    // An area at 0 (1024 bytes of 5Ah), operands from 1024.
    let mut data = vec![0x5au8; 1024];
    let mut random = Random(0x3333);
    for _ in 0..16 {
        data.extend(random.next().to_le_bytes());
    }
    let op = 1024;
    let mut code = begun();
    // XSAVE of everything, and its header's first word to RAX.
    let in_use = |code: &mut Vec<u8>| {
        code.extend([0xb8, 7, 0, 0, 0, 0x31, 0xd2, 0x0f, 0xae]);
        code.extend(mem(4, 0));
        general(code, 0, 512);
    };
    // FXSAVE, and the x87's part read back.
    let seen = |code: &mut Vec<u8>| {
        code.extend([0x0f, 0xae]);
        code.extend(mem(0, 0));
        // mov eax, [rsi]: the control and status words; movzx ecx, byte [rsi + 4]:
        // the tags.
        code.push(0x8b);
        code.extend(mem(0, 0));
        code.extend([0x0f, 0xb6]);
        code.extend(mem(1, 4));
        for i in 0..8 {
            // mov rdx, [the register's fraction]; movzx ebx, word [its exponent]
            general(code, 2, 32 + 16 * i);
            code.extend([0x0f, 0xb7]);
            code.extend(mem(3, 40 + 16 * i));
        }
    };
    let mm = |code: &mut Vec<u8>, bytes: &[u8]| code.extend(bytes);
    // A new program: nothing in use. Then EMMS and a load of an MMX register, either
    // first: each alone is to say the x87 is in use.
    in_use(&mut code);
    for step in 0..2 {
        if (step == 0) == emms_first {
            mm(&mut code, &[0x0f, 0x77]);
        } else {
            code.extend([0x0f, 0x6f]); // movq mm3, [op]
            code.extend(mem(3, op));
        }
        in_use(&mut code);
        seen(&mut code);
    }
    // The x87 with two numbers on its stack; then instructions of MMX registers: one
    // that writes a register, one that only reads one, a store, and EMMS.
    for kind in 0..6 {
        mm(&mut code, &[0xdb, 0xe3, 0xd9, 0xe8, 0xd9, 0xeb]); // fninit; fld1; fldpi
        seen(&mut code);
        match kind {
            0 => {
                code.extend([0x0f, 0x6e]); // movd mm0, [op + 8]
                code.extend(mem(0, op + 8));
            }
            1 => mm(&mut code, &[0x0f, 0xd7, 0xc5]), // pmovmskb eax, mm5
            2 => {
                code.extend([0x0f, 0x7f]); // movq [op + 64], mm6
                code.extend(mem(6, op + 64));
            }
            3 => mm(&mut code, &[0x0f, 0xfc, 0xca]), // paddb mm1, mm2
            4 => mm(&mut code, &[0xf3, 0x0f, 0xd6, 0xc7]), // movq2dq xmm0, mm7
            _ => mm(&mut code, &[0xf2, 0x0f, 0xd6, 0xe1]), // movdq2q mm4, xmm1
        }
        seen(&mut code);
        mm(&mut code, &[0x0f, 0x77]);
        seen(&mut code);
    }
    // The conversions from an MMX register or memory: with the x87's stack as above.
    for kind in 0..6 {
        mm(&mut code, &[0xdb, 0xe3, 0xd9, 0xe8, 0xd9, 0xeb]);
        match kind {
            0 => {
                code.extend([0x0f, 0x2a]); // cvtpi2ps xmm0, [op]
                code.extend(mem(0, op));
            }
            1 => {
                code.extend([0x66, 0x0f, 0x2a]); // cvtpi2pd xmm0, [op]
                code.extend(mem(0, op));
            }
            2 => mm(&mut code, &[0x0f, 0x2a, 0xc1]), // cvtpi2ps xmm0, mm1
            3 => mm(&mut code, &[0x66, 0x0f, 0x2a, 0xc1]), // cvtpi2pd xmm0, mm1
            4 => {
                code.extend([0x0f, 0x2d]); // cvtps2pi mm2, [op + 16]
                code.extend(mem(2, op + 16));
            }
            _ => mm(&mut code, &[0x66, 0x0f, 0x2c, 0xd0]), // cvttpd2pi mm2, xmm0
        }
        seen(&mut code);
    }
    in_use(&mut code);
    code.extend(ENDED);
    file(data, code)
}

/// The cases that are not made from rows.
pub fn others() -> Vec<Other> {
    vec![
        Other { name: "v_mmx", what: "emms, and the x87 after instructions of MMX registers", program: mmx(true) },
        Other { name: "v_mmx_first", what: "the same, an MMX register loaded before the first emms", program: mmx(false) },
        Other { name: "v_fsgsbase", what: "rdfsbase, rdgsbase, wrfsbase, wrgsbase", program: fsgsbase() },
        Other { name: "v_xsave", what: "xgetbv, xsave, xsaveopt, xrstor", program: xsave() },
        Other { name: "v_vzero", what: "vzeroupper, vzeroall", program: vzero() },
        Other { name: "v_mxcsr", what: "ldmxcsr, stmxcsr, and the same behind VEX", program: mxcsr() },
        Other { name: "v_cmpxchg16b", what: "cmpxchg16b", program: exchange(true) },
        Other { name: "v_cmpxchg8b", what: "cmpxchg8b", program: exchange(false) },
        Other { name: "v_fisttp", what: "fisttp", program: fisttp() },
    ]
}
