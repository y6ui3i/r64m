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
}

/// The program's code as it is written, with the encodings the cases use: the
/// first operand's registers are XMM0 and RAX, the second's XMM1, what is read back
/// goes to XMM2 and RCX, and RSI is where the data is.
struct Code {
    bytes: Vec<u8>,
    row: Row,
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
    fn row(&mut self, wide: bool, modrm: &[u8], byte: Option<u8>) {
        let row = self.row.clone();
        self.put(row.pp, wide, &row.map, row.op, modrm, if row.byte { byte } else { None });
    }

    /// The row's instruction behind a VEX prefix: of three bytes if `three`, else of
    /// two; `long` for 256 bits; `v` the register in vvvv, if the row names one.
    /// `wide` is VEX.W, which only the prefix of three bytes has.
    fn row_vex(&mut self, three: bool, long: bool, wide: bool, v: Option<u8>, modrm: &[u8], byte: Option<u8>) {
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
    let trials = if strings { TRIALS_OF_STRINGS } else { TRIALS };
    let mut data = Vec::with_capacity(trials * SLOT);
    for trial in 0..trials {
        for word in 0..SLOT / 8 {
            let mut w = random.word();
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
            if trial % 4 == 3 && (word == 2 || word == 4) {
                w = random.next() % 70;
            }
            data.extend(w.to_le_bytes());
        }
    }
    let mut c = Code { bytes: Vec::new(), row: row.clone() };
    // mov rsp, TOP - 100h; mov esi, DATA
    c.bytes.extend([0x48, 0xc7, 0xc4]);
    c.bytes.extend(((TOP - 0x100) as u32).to_le_bytes());
    c.bytes.push(0xbe);
    c.bytes.extend((DATA as u32).to_le_bytes());
    // The legacy forms, for a row that has one.
    for trial in 0..if row.enc & 1 != 0 { trials } else { 0 } {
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

/// The cases that are not made from rows.
pub fn others() -> Vec<Other> {
    vec![
        Other { name: "v_vzero", what: "vzeroupper, vzeroall", program: vzero() },
        Other { name: "v_mxcsr", what: "ldmxcsr, stmxcsr, and the same behind VEX", program: mxcsr() },
        Other { name: "v_cmpxchg16b", what: "cmpxchg16b", program: exchange(true) },
        Other { name: "v_cmpxchg8b", what: "cmpxchg8b", program: exchange(false) },
        Other { name: "v_fisttp", what: "fisttp", program: fisttp() },
    ]
}
