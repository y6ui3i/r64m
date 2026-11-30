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
            let mut f = line.splitn(6, ' ');
            let mut next = || f.next().unwrap_or_else(|| panic!("a row's line is short: {line}"));
            Row {
                map: next().to_string(),
                pp: next().parse().unwrap(),
                op: u8::from_str_radix(next(), 16).unwrap(),
                ops: next().to_string(),
                byte: next() == "1",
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
    for trial in 0..trials {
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
    // mov eax, 60; xor edi, edi; syscall
    c.bytes.extend([0xb8, 60, 0, 0, 0, 0x31, 0xff, 0x0f, 0x05]);

    // The file: the ELF header, one program header, the data at 100h, the code.
    let entry = DATA + data.len() as u64;
    let size = 0x100 + data.len() + c.bytes.len();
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
    file.extend(c.bytes);
    Some(file)
}
