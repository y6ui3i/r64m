//! Running a program with the JIT: which addresses have a block, when one is made,
//! what is done when one is left, and the check of every block against the
//! interpreter (ADR 0014, points 2, 7, 8 and 11).

use super::translate::{self, Built};
use super::{a64, enter, Code, CPU, LEFT_AT_END, LEFT_FOR_THE_INTERPRETER, REASON, TABLE_BITS, TABLE_BITS_MOST};
use crate::cpu::{self, Cpu, Step, Stop};
use std::mem::offset_of;
use crate::mem::{Access, Mem, PAGE};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// A block is made when its first address has been arrived at this often, unless
/// another number is asked for. Measured in R031 on `cc1`: making a block costs
/// about what interpreting it twenty times does, so g64m's 16 waited too long; 1 to
/// 4 are alike on a long compilation and 1 is worse on a short one.
pub const HOT: u8 = 4;

/// Once a thread has made this many blocks, it makes one at an address's first
/// arrival (R226): a process that has come so far goes on, and what it comes to
/// then it mostly comes to again. `HOT` is for the short process, most of whose
/// code runs once or twice and is not worth a block (a small program's compiling
/// makes some ten thousand in its largest process). Only where no number was
/// asked for (`Jit::settling`).
pub const LONG: u64 = 1 << 14;
/// A host page whose blocks have been forgotten this often for a write to it is not
/// translated from again: it holds data that changes beside its code.
const GIVEN_UP: u8 = 8;
/// How much generated code there may be before all of it is forgotten.
const CODE_BYTES: usize = 64 << 20;

/// Whether what leaves for r64m is written away from the blocks' code (R228).
/// `R64M_TOGETHER` in the environment keeps it after each block, for the measure.
pub static APART: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// How often an instruction is begun again because the host refused a store that
/// the list allows (R057), before the refusal is taken for one that stays.
const MOST_REFUSALS: u32 = 1000;

/// What is known of an address that has been arrived at.
#[derive(Clone, Copy)]
enum Place {
    /// How often, with no block there yet.
    Heat(u8),
    /// The block that begins there, as its place in `blocks`.
    Block(usize),
    /// Arrived at often enough and no block made: its first instruction is not
    /// translated. The interpreter runs it in a block's stead, and the instruction
    /// after it is where the next block may begin (R016).
    StoodIn,
}

/// A hash of an address that is one multiplication: the map of places is looked in
/// for every arrival, and the standard hash is made to withstand what an address is
/// not (R016).
#[derive(Default)]
struct OfAddress(u64);

impl Hasher for OfAddress {
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ *b as u64).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = v.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    fn finish(&self) -> u64 {
        self.0 ^ self.0 >> 29
    }
}

struct Block {
    code: *const u8,
    /// For each of its instructions, where its code begins (in host instructions from
    /// the block's start) and its address in the guest, as bytes after the block's
    /// first instruction (`first`). Half the size of the two as they are made, and
    /// no room kept for more (R051: with the room, 6.9 MB of a thread's 22.7).
    starts: Box<[(u32, u32)]>,
    /// The guest's address of its first instruction.
    first: u64,
    /// The host pages of the guest's memory its instructions lie in.
    pages: (u64, u64),
    /// Where its instructions begin and end in the guest.
    guest: (u64, u64),
    /// Whether its host pages are marked as holding translated code, so that a store
    /// to them is caught: only if the guest may write what it was made from (ADR
    /// 0016). Code the guest may not write does not change.
    guarded: bool,
    /// The jumps in other blocks (or in this one) that were rewritten to come here.
    incoming: Vec<(u64, u64)>,
    /// The landings of returns in it (R046): the guest's return address and the
    /// host's address of the landing.
    pads: Vec<(u64, u64)>,
    /// Its runs of packed operations that are looked at once (R301).
    runs: Box<[translate::Run]>,
}

impl Block {
    /// The guest's address of its instruction `i`.
    fn at(&self, i: usize) -> u64 {
        self.first + self.starts[i].1 as u64
    }
}

/// A block as `--jit-count` keeps it (R076): its counters, and for each of its
/// instructions the length of its code and its kind.
pub struct Counted {
    entry: u32,
    exits: Vec<(u32, u32)>,
    lens: Vec<u32>,
    kinds: Vec<Vec<u8>>,
}

/// What `--jit-count` says: for each kind of instruction how often it ran and how
/// many of the host's instructions that was; and in all, how often blocks were
/// begun.
pub fn count_report(blocks: &[Counted]) -> (Vec<(Vec<u8>, u64, u64)>, u64) {
    let counts = std::ptr::addr_of!(translate::COUNTS) as *const u64;
    let read = |c: u32| unsafe { counts.add(c as usize).read() };
    let mut by_kind: HashMap<Vec<u8>, (u64, u64)> = HashMap::new();
    let mut begun = 0;
    for b in blocks {
        let entered = read(b.entry);
        begun += entered;
        // Instruction i ran each time the block was begun but for the ways out
        // taken after fewer than i + 1 instructions.
        let mut left = vec![0u64; b.lens.len() + 1];
        for &(c, n) in &b.exits {
            left[(n as usize).min(b.lens.len())] += read(c);
        }
        let mut gone = 0;
        for i in 0..b.lens.len() {
            gone += left[i];
            let ran = entered.saturating_sub(gone);
            let k = by_kind.entry(b.kinds[i].clone()).or_default();
            k.0 += ran;
            k.1 += ran * b.lens[i] as u64;
        }
    }
    let mut rows: Vec<_> = by_kind.into_iter().map(|(k, (n, h))| (k, n, h)).collect();
    rows.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    (rows, begun)
}

/// What is counted for `--jit-stats`.
#[derive(Default)]
pub struct Stats {
    pub blocks: u64,
    pub entered: u64,
    pub in_blocks: u64,
    /// With `--jit-check`: the blocks run that could not be held to the interpreter
    /// (the memory is another thread's or another process's too).
    pub unchecked: u64,
    pub faults: u64,
    pub forgotten: u64,
    pub emptied: u64,
    pub checked: u64,
    pub joined: u64,
    pub beside: u64,
    /// Why generated code was left (R073): for the interpreter; at a way out not yet
    /// joined to the block it goes to; by an address looked up in the table and not
    /// found there; and of those, how often the place held another address, which
    /// was put out for this one.
    pub left_for_interpreter: u64,
    pub left_unjoined: u64,
    pub left_missed: u64,
    pub missed_taken: u64,
    /// How often the table was made larger (R074).
    pub grown: u64,
    /// The guest's instructions translated, over all blocks made (R079).
    pub translated: u64,
    /// What a way out not yet joined arrived at (R075): a block (it is joined now),
    /// an address where no block can begin, or one not arrived at often enough yet.
    pub unjoined_to_block: u64,
    pub unjoined_to_stood_in: u64,
    pub unjoined_to_cold: u64,
    /// How long the making of blocks took, and the running of generated code, in
    /// nanoseconds: the rest of a run is the interpreter and r64m's own keeping.
    pub making: u64,
    pub running: u64,
    /// Blocks taken from the cache of translations (ADR 0021), not translated.
    pub from_cache: u64,
    /// Instructions of which the host refused an ordered access for its alignment,
    /// each remembered and its block dropped to be made again (R271).
    pub refused: u64,
    /// Runs of packed operations given up (R301): left from inside.
    pub given_up: u64,
}

pub struct Jit {
    code: Code,
    /// The vectors of the next translation (R201).
    spare: translate::Spare,
    /// The instructions of which the host refused an ordered access for its
    /// alignment (R271): translated again, their accesses are plain ones between
    /// barriers.
    refused: translate::Refused,
    /// The instructions of runs (R301) that were left from inside: what is not a
    /// number came of one, or the host faulted. No run holds them again.
    given_up: translate::Refused,
    /// How many blocks had been made when each of them was first refused (R286).
    refused_when: HashMap<u64, usize>,
    blocks: Vec<Block>,
    /// What is known of each address arrived at.
    places: HashMap<u64, Place, BuildHasherDefault<OfAddress>>,
    /// The landing of a return to each address that is some call's return address
    /// (R046): what the table gives for it, in place of the block there.
    pads: HashMap<u64, u64, BuildHasherDefault<OfAddress>>,
    /// How often a host page's blocks were forgotten for a write.
    writes: HashMap<u64, u8>,
    /// For each of the guest's own 4 KB pages, how many blocks have an instruction
    /// in it. A host page may be larger: a store to it need not be a store to code.
    holds: HashMap<u64, u32>,
    /// The guest's pages that anything is known of (`places`) or that a block rests
    /// on, since generated code was last emptied: so that a change of mapping
    /// elsewhere, which is nearly all of them, is seen at once to concern nothing
    /// (R029: `cc1` maps memory many thousand times, and each was a walk through
    /// every place known).
    known: std::collections::BTreeSet<u64>,
    /// Blocks are made with ordered loads and stores (ADR 0019, point D): from when
    /// the memory is first shared with another thread, or because it was asked for
    /// (`--jit-ordered`, to measure what it costs).
    pub ordered: bool,
    /// How many stores into guarded code, by any thread, this thread has taken
    /// account of (`Mem::guarded_writes`).
    writes_seen: u64,
    /// Whether the making of blocks and the running of generated code are timed
    /// (`--jit-stats`).
    pub timed: bool,
    /// Every block is compared with the interpreter.
    check: bool,
    /// When asked for (`--jit-why`): how often the interpreter ran an instruction
    /// while the JIT was on, by the instruction's first bytes (its prefixes and
    /// opcode, and the ModRM byte's field where the opcode is a group).
    pub why: Option<HashMap<Vec<u8>, u64>>,
    /// With it: of those, the ones run at an address where no block can begin, which
    /// every way out to it leaves generated code for (R075).
    pub why_stood: Option<HashMap<Vec<u8>, u64>>,
    /// For `--jit-why` (R283): why the last making of a block made none (1 the
    /// page is given up, 2 nothing was translated, 3 it could not be kept), and
    /// that reason for each address marked as standing in.
    failed: u8,
    stood_for: HashMap<u64, u8>,
    /// How often an address is arrived at before its block is made.
    hot: u8,
    /// How many blocks made make every arrival hot enough (`LONG`), or never.
    long: u64,
    /// The jump the last block was left by, if it can be rewritten to go to the block
    /// at the address it left for; zero if there is none to rewrite.
    from: u64,
    /// What generated code looks in when where it goes is not a constant: for a place
    /// chosen by an address's low bits, the address and where its block's code is. A
    /// place with no block holds an address no place is chosen by and `miss`.
    table: Box<[[u64; 2]]>,
    /// A table of the same size with every place empty: the thread's table while a
    /// signal waits for it (R224).
    none: Box<[[u64; 2]]>,
    /// Where generated code has the instruction of each lookup that says the table's
    /// size, to be written again when it grows (R074); and how many addresses have
    /// been put out of the table since it last grew.
    lookups: Vec<u64>,
    put_out: u64,
    /// With `--jit-count`: each block made, for the report (R076).
    pub counted: Vec<Counted>,
    /// Code that leaves for Rust with RIP as generated code had it in x16: what an
    /// empty place of the table sends to, so that no place can send astray.
    miss: u64,
    pub stats: Stats,
}

/// Whether each thread says what its blocks hold as they grow (`--jit-memory`).
pub static SAY_MEMORY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Why `run` came back.
pub enum Event {
    Syscall,
    /// A signal waits for the thread: nothing more is run until it is delivered.
    Signal,
    Stop(Stop),
    /// A block and the interpreter did not agree (`--jit-check`): what differed.
    Differs(String),
}

impl Jit {
    pub fn new(check: bool, hot: u8) -> std::io::Result<Jit> {
        let mut jit = Jit::bare(check, hot)?;
        jit.clear_table();
        Ok(jit)
    }

    /// The code an empty place of the table sends to, written at the start of the
    /// piece (again each time it is emptied), and every place made empty.
    fn clear_table(&mut self) {
        let miss = [
            a64::mem_imm(a64::Size::X, a64::Mem::Store, a64::ZR, CPU, offset_of!(Cpu, left_from) as u32),
            a64::mem_imm(a64::Size::X, a64::Mem::Store, REASON, CPU, offset_of!(Cpu, rip) as u32),
            a64::movz(true, REASON, LEFT_AT_END as u16, 0),
            a64::mem_imm(a64::Size::X, a64::Mem::Load, 17, CPU, offset_of!(Cpu, way_out) as u32),
            a64::br(17),
        ];
        self.miss = self.code.append(&miss).expect("room in a piece just emptied") as u64;
        // An address with every bit set chooses the last place; whatever is asked of
        // an empty place, its code is the way out.
        self.table.fill([u64::MAX, self.miss]);
        self.none = vec![[u64::MAX, self.miss]; self.table.len()].into_boxed_slice();
    }

    /// The place in a table of `len` places that an address chooses.
    fn place(len: usize, rip: u64) -> usize {
        (rip as usize) & (len - 1)
    }

    /// The table four times larger (R074): what it holds put in the new places, and
    /// every lookup in generated code told the new size.
    fn grow(&mut self) {
        let bits = self.table.len().trailing_zeros();
        if bits >= TABLE_BITS_MOST {
            return;
        }
        let bits = (bits + 2).min(TABLE_BITS_MOST);
        let mut table = vec![[u64::MAX, self.miss]; 1 << bits].into_boxed_slice();
        for &[rip, to] in self.table.iter() {
            if rip != u64::MAX {
                table[Self::place(table.len(), rip)] = [rip, to];
            }
        }
        self.none = vec![[u64::MAX, self.miss]; table.len()].into_boxed_slice();
        self.table = table;
        let word = translate::lookup_word(bits);
        for &at in &self.lookups {
            unsafe { self.code.rewrite(at as *const u8, word) };
        }
        self.put_out = 0;
        self.stats.grown += 1;
    }

    /// The same with `HOT`, and then with 1 once `LONG` blocks are made.
    pub fn settling(check: bool) -> std::io::Result<Jit> {
        let mut jit = Jit::new(check, HOT)?;
        jit.long = LONG;
        Ok(jit)
    }

    fn bare(check: bool, hot: u8) -> std::io::Result<Jit> {
        Ok(Jit {
            spare: Default::default(),
            refused: Default::default(),
            given_up: Default::default(),
            refused_when: HashMap::new(),
            code: Code::new(CODE_BYTES)?,
            blocks: Vec::new(),
            places: HashMap::default(),
            pads: HashMap::default(),
            known: Default::default(),
            // (The tests can be run with every block ordered: R64M_ORDERED.)
            ordered: cfg!(test) && std::env::var_os("R64M_ORDERED").is_some(),
            writes_seen: 0,
            timed: false,
            writes: HashMap::new(),
            holds: HashMap::new(),
            check,
            why: None,
            why_stood: None,
            failed: 0,
            stood_for: HashMap::new(),
            hot: hot.max(1),
            long: u64::MAX,
            from: 0,
            table: vec![[0, 0]; 1 << TABLE_BITS].into_boxed_slice(),
            none: Box::default(),
            lookups: Vec::new(),
            put_out: 0,
            counted: Vec::new(),
            miss: 0,
            stats: Stats::default(),
        })
    }

    /// Runs the program from where the CPU is, by blocks where there are blocks and by
    /// the interpreter where there are none, until a system call or a stop.
    pub fn run(&mut self, c: &mut Cpu, m: &mut Mem) -> Event {
        // A block begins where a jump arrives, and after an instruction that the
        // interpreter runs because no block could begin with it: there the address is
        // looked up.
        let mut arrived = true;
        // How often in a row the host has refused a store that the list allows (see
        // the arms for it below).
        let mut refused = 0u32;
        self.from = 0;
        loop {
            // What other threads have done since the last look: to the list of
            // regions, and to code that is guarded (ADR 0019). A thread that stored
            // into such code could drop only its own blocks; every other thread drops
            // its guarded ones here, when it next comes by.
            if c.kick != 0 {
                // With the flags worked out: the handler's frame holds them.
                cpu::settle(c);
                return Event::Signal;
            }
            m.sync();
            if !self.ordered && m.must_order() {
                // A second thread, on a host that does not order memory as x86 does
                // by itself: every block from here on is ordered, and those made
                // before are dropped.
                self.ordered = true;
                self.empty(m);
                arrived = true;
            }
            let writes = m.guarded_writes();
            if writes != self.writes_seen {
                self.writes_seen = writes;
                if !self.holds.is_empty() {
                    self.empty(m);
                    arrived = true;
                }
            }
            // Is the interpreter about to run an instruction that no block begins with?
            let mut stands_in = false;
            // Or one that a block left to it from inside (a case of it that is not
            // translated, a fault)? After it the address is looked up again: what
            // follows may be a long way from the next jump, and was the
            // interpreter's all that way before (R043: sixty instructions for every
            // ADC that could not be told its carry, in code written without jumps).
            let mut left_inside = false;
            if arrived {
                // (Asked once, R316: for the count and for what is done.)
                let place = self.places.get(&c.rip).copied();
                if self.from != 0 {
                    match place {
                        Some(Place::Block(_)) => self.stats.unjoined_to_block += 1,
                        Some(Place::StoodIn) => self.stats.unjoined_to_stood_in += 1,
                        _ => self.stats.unjoined_to_cold += 1,
                    }
                }
                match place {
                    // A block is begun only with RSP within the guest's memory (R208);
                    // else the instruction is the interpreter's.
                    Some(Place::Block(_)) if c.reg[4] >= m.size() => stands_in = true,
                    Some(Place::Block(id)) => {
                        // The block before left by a jump to this address: from now on
                        // it comes here by itself. (Not when each block is to be
                        // checked.)
                        if self.from != 0 && !self.check {
                            self.join(self.from, id);
                        }
                        // And generated code that comes to this address by a return
                        // or through an operand finds it in the table from now on.
                        if !self.check {
                            // (The block's second way in: a lookup needs no look, R224.)
                            let to = self.pads.get(&c.rip).copied().unwrap_or(self.blocks[id].code as u64 + 4);
                            let place = &mut self.table[Self::place(self.table.len(), c.rip)];
                            let put_out = self.from == 0 && place[0] != c.rip && place[0] != u64::MAX;
                            *place = [c.rip, to];
                            if put_out {
                                self.stats.missed_taken += 1;
                                self.put_out += 1;
                                if self.put_out >= self.table.len() as u64 {
                                    self.grow();
                                }
                            }
                        }
                        match self.run_block(id, c, m) {
                            Ok(whole) => {
                                arrived = whole;
                                left_inside = !whole;
                            }
                            Err(differs) => return Event::Differs(differs),
                        }
                        // Left by a fault: the interpreter meets the instruction next,
                        // whatever block may begin there.
                        if arrived {
                            self.from = c.left_from;
                            continue;
                        }
                    }
                    Some(Place::StoodIn) => stands_in = true,
                    known => {
                        let heat = match known {
                            Some(Place::Heat(n)) => n + 1,
                            _ => 1,
                        };
                        // A block kept by an earlier process (ADR 0021) is taken where
                        // it would have been made, not before: made at an address's
                        // first arrival, blocks fail Java's keytool (R084, R085).
                        if heat < self.hot && self.stats.blocks < self.long {
                            if self.places.insert(c.rip, Place::Heat(heat)).is_none() {
                                self.know(c.rip);
                            }
                        } else if super::cache::on() && self.timed_from_cache(c.rip, m) {
                            continue;
                        } else if {
                            // What the record of the flags is here, for a block that
                            // begins with a conditional jump (R203).
                            self.spare.record = c.flag_rec[0];
                            self.timed_make(c.rip, m)
                        } {
                            continue;
                        } else {
                            if self.places.insert(c.rip, Place::StoodIn).is_none() {
                                self.know(c.rip);
                            }
                            if self.why_stood.is_some() {
                                self.stood_for.insert(c.rip, self.failed);
                            }
                            stands_in = true;
                        }
                    }
                }
            }
            // The interpreter reads the flags: they are worked out from what generated
            // code left of them, which is not done after every block (R009). And a jump
            // that left a block for here is not one to the block that comes after this
            // instruction.
            self.from = 0;
            let record = c.flag_rec[0];
            cpu::settle(c);
            let before = c.rip;
            if let Some(why) = &mut self.why {
                *why.entry(key_of(m, before)).or_insert(0) += 1;
            }
            if let (true, Some(why)) = (stands_in, &mut self.why_stood) {
                // With the record the flags were left in (its first word's lower four
                // bytes: what is said of the carry beside, the carry that came in, the
                // kind and the width), or none (RFLAGS has them).
                let mut key = key_of(m, before);
                key.extend([0xee, (record >> 24) as u8, (record >> 16) as u8, (record >> 8) as u8, record as u8]);
                // And why (R283): b0, a block is there and RSP is outside the
                // guest's memory; c1 to c3, what the making of one failed by.
                key.push(match self.places.get(&before) {
                    Some(Place::Block(_)) => 0xb0,
                    _ => 0xc0 | self.stood_for.get(&before).copied().unwrap_or(0),
                });
                *why.entry(key).or_insert(0) += 1;
            }
            // An instruction that faults at its store may have changed the flags or a
            // register on the way to it (ADC to memory has its carry, XADD its
            // register): what they were is kept, for the two cases below in which the
            // instruction is run again.
            let (regs, flags) = (c.reg, c.rflags);
            match cpu::step(c, m) {
                Ok(Step::Next) => {
                    refused = 0;
                    arrived = stands_in || left_inside || c.rip < before || c.rip > before.wrapping_add(15);
                }
                Ok(Step::Syscall) => return Event::Syscall,
                // A store to a host page that holds translated code. If it is to the
                // code (the guest's own page written has a block's instruction in it):
                // the translations are forgotten, the page can be written again, and
                // the store is made. If it is to data that only shares the host's page
                // with code (R010): the page is opened for this one instruction.
                // (Asked of the list as it is now: another thread may have marked
                // the page since this one last looked, and the host then refused a
                // store that this thread's copy of the list allowed.)
                Err(Stop::Fault(f)) if f.access == Access::Write && { m.sync(); m.is_code(f.addr) } => {
                    (c.reg, c.rflags) = (regs, flags);
                    // An instruction writes 512 bytes at most: two of the guest's pages.
                    let page = f.addr & !(PAGE - 1);
                    if self.holds.contains_key(&page) || self.holds.contains_key(&(page + PAGE)) {
                        self.forget(f.addr, m);
                        arrived = false;
                        continue;
                    }
                    let (start, end) = m.host_pages(page, page + 2 * PAGE);
                    self.stats.beside += 1;
                    self.writes_seen = m.wrote_guarded();
                    let _ = m.mark_code(start, end, false);
                    let stepped = cpu::step(c, m);
                    // Closed again where code is: every host page that a block lies in.
                    for at in (start..end).step_by(m.host_page() as usize) {
                        if (at..at + m.host_page()).step_by(PAGE as usize).any(|p| self.holds.contains_key(&p)) {
                            let _ = m.mark_code(at, at + 1, true);
                        }
                    }
                    match stepped {
                        Ok(Step::Next) => arrived = stands_in || left_inside || c.rip < before || c.rip > before.wrapping_add(15),
                        Ok(Step::Syscall) => return Event::Syscall,
                        // Closed again before the store was made: another thread
                        // made a block from the page in that moment (R055: the
                        // JVM writes code beside code its other threads run, and
                        // was sent this fault as its own, one run in six under
                        // load). The instruction is begun again, as it began.
                        Err(Stop::Fault(again)) if again.access == Access::Write && { m.sync(); m.is_code(again.addr) } => {
                            (c.reg, c.rflags) = (regs, flags);
                            arrived = false;
                            continue;
                        }
                        Err(Stop::Fault(f)) if f.access == Access::Write && refused < MOST_REFUSALS && m.is_shared() && m.guest_may_write(f.addr, f.addr + 1) => {
                            (c.reg, c.rflags) = (regs, flags);
                            refused += 1;
                            std::thread::yield_now();
                            arrived = false;
                            continue;
                        }
                        Err(stop) => return Event::Stop(stop),
                    }
                }
                // Refused by the host where the list, as it is now, lets the guest
                // write, and no mark is on the page: it was closed when the store
                // was made and has been opened since, by another thread that stores
                // beside code and opens the page for its one instruction (R057: the
                // JVM was sent this as its own fault, one run in a hundred under
                // load). Not the guest's fault whatever the mark says at this
                // moment: the instruction is begun again. A refusal that stays
                // (nothing known does that) is said after a thousand tries.
                Err(Stop::Fault(f)) if f.access == Access::Write && refused < MOST_REFUSALS && m.is_shared() && m.guest_may_write(f.addr, f.addr + 1) => {
                    (c.reg, c.rflags) = (regs, flags);
                    refused += 1;
                    std::thread::yield_now();
                    arrived = false;
                    continue;
                }
                Err(stop) => return Event::Stop(stop),
            }
        }
    }

    /// For `--profile`: of a host address in this thread's generated code, the block
    /// it is in (by the guest's address of its first instruction), the guest's
    /// instruction, and how many host instructions it is from the block's start.
    pub fn where_is(&self, pc: usize) -> Option<(u64, u64, u32)> {
        let block = &self.blocks[self.blocks.partition_point(|b| b.code as usize <= pc).checked_sub(1)?];
        let word = ((pc - block.code as usize) / 4) as u32;
        let i = block.starts.partition_point(|&(start, _)| start <= word).saturating_sub(1);
        Some((block.first, block.at(i), word))
    }

    /// For `--profile`: of a host address in this thread's generated code, the kind
    /// of the guest's instruction it is in (as `key_of` names kinds), or nothing
    /// named where it is in a block's own beginning, before its first instruction.
    pub fn kind_at(&self, pc: usize, m: &Mem) -> Option<Vec<u8>> {
        let block = &self.blocks[self.blocks.partition_point(|b| b.code as usize <= pc).checked_sub(1)?];
        let word = ((pc - block.code as usize) / 4) as u32;
        let i = block.starts.partition_point(|&(start, _)| start <= word);
        Some(if i == 0 { Vec::new() } else { key_of(m, block.at(i - 1)) })
    }

    /// For `--profile`: every kind of instruction that was translated, how often,
    /// and into how many of the host's instructions in all. A block's last
    /// instruction is counted to where the next block begins, so the way out of the
    /// block is in it; the very last block made is left out for having no end known.
    /// With them, under no name, the blocks' own beginnings.
    pub fn costs(&self, m: &Mem) -> HashMap<Vec<u8>, (u64, u64)> {
        let mut all: HashMap<Vec<u8>, (u64, u64)> = HashMap::new();
        for pair in self.blocks.windows(2) {
            let (block, next) = (&pair[0], &pair[1]);
            let end = ((next.code as usize).wrapping_sub(block.code as usize) / 4) as u32;
            let Some(&(first, _)) = block.starts.first() else { continue };
            let entry = all.entry(Vec::new()).or_default();
            *entry = (entry.0 + 1, entry.1 + first as u64);
            for (i, &(start, _)) in block.starts.iter().enumerate() {
                let until = block.starts.get(i + 1).map_or(end, |&(next, _)| next);
                let kind = all.entry(key_of(m, block.at(i))).or_default();
                *kind = (kind.0 + 1, kind.1 + until.saturating_sub(start) as u64);
            }
        }
        all
    }

    /// And a block's code as it stands (to the next block's start, or 400
    /// instructions), with where each of the guest's instructions begins.
    pub fn code_of(&self, rip: u64) -> Option<(Vec<u32>, Vec<(u32, u64)>)> {
        let Some(&Place::Block(id)) = self.places.get(&rip) else { return None };
        let block = &self.blocks[id];
        let end = self.blocks.get(id + 1).map_or(400, |next| ((next.code as usize).wrapping_sub(block.code as usize) / 4).min(400));
        let words = unsafe { std::slice::from_raw_parts(block.code as *const u32, end) }.to_vec();
        Some((words, block.starts.iter().map(|&(word, after)| (word, block.first + after as u64)).collect()))
    }

    /// Rewrites the jump at `site` to go to a block's code. Where it went before (the
    /// code that hands its address to r64m, after its own block's end: R072) is kept,
    /// to point it back there if the block is forgotten.
    ///
    /// `site` as generated code left it in `left_from`: its low bit says that the
    /// jump goes on to an address after itself, and is joined to the block's second
    /// way in, past the look; one that goes back is joined to the look (R225).
    fn join(&mut self, site: u64, id: usize) {
        let to = self.blocks[id].code as i64 + 4 * (site & 1) as i64;
        let site = site & !3;
        let before = unsafe { (site as *const u32).read() };
        let unjoined = site.wrapping_add((((before << 6) as i32 >> 6) as i64 * 4) as u64);
        let words = (to - site as i64) / 4;
        let branch = (site as *const u8, a64::b(words as i32));
        self.blocks[id].incoming.push((site, unjoined));
        self.stats.joined += 1;
        // A conditional jump whose way taken is this branch alone goes to the block
        // itself, if it reaches: one branch taken where there were two (R195). Put
        // back to the branch with the rest of `incoming` if the block is forgotten.
        // The two are written together, the processor told once.
        if let Some(jump) = jump_to(site, unjoined) {
            let words = (to - jump as i64) / 4;
            if (-(1 << 18)..1 << 18).contains(&words) {
                let cond = unsafe { (jump as *const u32).read() } & 15;
                unsafe { self.code.rewrite_pair(branch, (jump as *const u8, a64::b_cond_bits(cond, words as i32))) };
                self.blocks[id].incoming.push((jump, site));
                return;
            }
        }
        unsafe { self.code.rewrite(branch.0, branch.1) };
    }

    /// Goes into generated code at one block, which may go on to others joined to it.
    /// `Ok(true)` if it was left at a block's end; `Ok(false)` if the host faulted,
    /// and then RIP is on the instruction that did.
    fn run_block(&mut self, id: usize, c: &mut Cpu, m: &mut Mem) -> Result<bool, String> {
        // (With more than one thread a block cannot be held to the interpreter: what
        // another thread writes between the two runs makes them differ rightly. Nor
        // where another process may write this one's memory: R131. Such blocks are
        // counted.)
        let alone = !m.is_shared() && !m.written_by_others();
        if self.check && !alone {
            self.stats.unchecked += 1;
        }
        let expected = if self.check && alone { self.interpreted(id, c, m) } else { None };
        let start = self.timed.then(std::time::Instant::now);
        c.no_table = self.none.as_ptr() as u64;
        (c.mem_now, c.x87_call) = (m as *mut Mem as u64, super::x87_call as *const () as u64);
        // (Nothing but the way out writes it while generated code runs.)
        let mxcsr = c.mxcsr;
        let reason = unsafe { enter(c, self.blocks[id].code, m.base(), self.table.as_ptr()) };
        if let Some(start) = start {
            self.stats.running += start.elapsed().as_nanos() as u64;
        }
        // What the blocks that were run to their ends ran.
        // (Without the count's top bit, which says that a signal waits.)
        let ran = c.ran & !(1 << 63);
        c.steps += ran;
        self.stats.in_blocks += ran;
        self.stats.entered += 1;
        match reason {
            LEFT_FOR_THE_INTERPRETER => self.stats.left_for_interpreter += 1,
            LEFT_AT_END if c.left_from != 0 => self.stats.left_unjoined += 1,
            LEFT_AT_END => self.stats.left_missed += 1,
            _ => {}
        }
        if reason == LEFT_FOR_THE_INTERPRETER {
            // RIP is on the instruction; what ran before it is counted.
            return Ok(false);
        }
        if reason != LEFT_AT_END {
            // Which block: they lie in the order they were made. Which instruction:
            // the last that begins at or before where the host was.
            let pc = c.fault_pc;
            let block = &self.blocks[self.blocks.partition_point(|b| b.code as u64 <= pc) - 1];
            let word = ((pc - block.code as u64) / 4) as u32;
            // A check's way out names its instruction by the address (R149).
            let i = if c.fault_addr & !0xffff == crate::jit::translate::CHECKED {
                (c.fault_addr & 0xffff) as usize
            } else {
                block.starts.partition_point(|&(start, _)| start <= word) - 1
            };
            let run = block.runs.iter().copied().find(|r| (r.first..r.first + r.many).contains(&(i as u16)));
            c.rip = block.at(i);
            c.steps += i as u64;
            self.stats.in_blocks += i as u64;
            self.stats.faults += 1;
            // Refused for its alignment, an ordered access that is no multiple of
            // its size: the interpreter makes it this once, and the block is made
            // again with the instruction's accesses plain ones (R271).
            let word = unsafe { (pc as *const u32).read() };
            // (R286.) And so is every other block that holds the instruction and
            // was made before it was known to be refused: such a block is refused
            // at it later, and kept as it is would be refused, by a signal, every
            // time it runs. A block made since (what was made did not go by the
            // set) is kept: dropped, it would be made the same again for ever.
            if c.fault_unaligned && a64::ordered_size(word).is_some_and(|size| c.fault_addr % size != 0) {
                let (first, found) = (block.first, self.blocks.partition_point(|b| b.code as u64 <= pc) - 1);
                let known = self.refused_when.get(&c.rip).copied();
                if known.is_none() {
                    self.refused.insert(c.rip);
                    self.refused_when.insert(c.rip, self.blocks.len());
                    self.stats.refused += 1;
                }
                if known.is_none_or(|made| found < made) {
                    self.drop_block(first, found);
                }
                if let Some(run) = run {
                    self.begin_run_again(&run, found, i, c, m, mxcsr);
                }
            } else if let Some(run) = run {
                // From inside a run (R301): its look found what is not a number, or a
                // load of it faulted. Neither is likely to be the last time: the
                // instructions are looked at one by one from now on.
                let found = self.blocks.partition_point(|b| b.code as u64 <= pc) - 1;
                let first = run.first as usize;
                for i in first..first + run.many as usize {
                    self.given_up.insert(self.blocks[found].at(i));
                }
                self.stats.given_up += 1;
                self.begin_run_again(&run, found, i, c, m, mxcsr);
                self.drop_block(self.blocks[found].first, found);
            }
            return Ok(false);
        }
        if let Some((want, written)) = expected {
            self.stats.checked += 1;
            cpu::settle(c);
            if let Some(what) = differs(&want, c, &written, m) {
                let block = &self.blocks[id];
                let (n, from) = (block.starts.len(), block.first);
                // With the block's own bytes: what it is can then be read at once.
                let (code, have) = m.code_at(from);
                let bytes = unsafe { std::slice::from_raw_parts(code, have.min((block.guest.1 - from) as usize).min(48)) };
                return Err(format!("the block of {n} instructions at {from:#x} ({bytes:02x?}): {what}"));
            }
        }
        Ok(true)
    }

    /// The CPU as it was when block `id` began the run (R301), of which it has been
    /// left at the block's instruction `i`: what the run wrote was put aside, and is
    /// put back. `mxcsr` is MXCSR as it was when generated code was gone into.
    fn begin_run_again(&mut self, run: &translate::Run, id: usize, i: usize, c: &mut Cpu, m: &mut Mem, mxcsr: u32) {
        let back = i - run.first as usize;
        c.rip = self.blocks[id].at(run.first as usize);
        c.steps -= back as u64;
        self.stats.in_blocks -= back as u64;
        for r in 0..16 {
            if run.general >> r & 1 == 1 {
                c.reg[r] = c.aside_reg[r];
            }
            if run.low >> r & 1 == 1 {
                let two = 2 * r..2 * r + 2;
                c.xmm[two.clone()].copy_from_slice(&c.aside[two]);
            }
        }
        if run.record {
            c.flag_rec = c.aside_rec;
        }
        // What the run's operations raised they raise again; but an FMA may have
        // raised an invalid operation that x86 does not (R234). Whether one was
        // raised before the run the host's one flag does not say: it is taken back
        // if the run has such an FMA. (Wrong only where a comparison that stays in
        // generated code raised it too, since that was last gone into.)
        if c.mxcsr & !mxcsr & 1 != 0 {
            let mut again = c.clone();
            cpu::settle(&mut again);
            for _ in 0..=back {
                if translate::multiplies_nothing_by_infinity(&again, m) {
                    c.mxcsr &= !1;
                    break;
                }
                if !matches!(cpu::step(&mut again, m), Ok(Step::Next)) {
                    break;
                }
            }
        }
    }

    /// For `--jit-check`: what the interpreter makes of a block's instructions. The
    /// CPU is not touched and the memory is put back as it was; what comes back is the CPU as the
    /// interpreter left it and what it wrote. `None` if the interpreter did not get
    /// through them all (a fault): then there is nothing to compare a whole block with.
    fn interpreted(&self, id: usize, c: &Cpu, m: &mut Mem) -> Option<(Cpu, Vec<(u64, Vec<u8>)>)> {
        let n = self.blocks[id].starts.len();
        // On a copy: the thread's own `Cpu` holds the word the host's handler sets
        // when a signal arrives, and is not to be written over with what it was
        // before. (It was, until R043: a signal that arrived while the interpreter
        // ran here was noted and never looked for, and a guest in a loop without
        // calls went round for ever. About two runs in a hundred under load.)
        let mut alone = c.clone();
        // The flags as the record says them: the pass through the block before may
        // have been one that was not compared, and then nothing worked them out.
        cpu::settle(&mut alone);
        m.log_writes();
        let mut whole = true;
        for _ in 0..n {
            let (at, count) = (alone.rip, alone.reg[cpu::RCX]);
            if !matches!(cpu::step(&mut alone, m), Ok(Step::Next)) {
                whole = false;
                break;
            }
            // A repeated move or store that the interpreter does one element at a
            // time (its two places overlap): it stays where it is and has counted
            // RCX down by one. A block does all of it or leaves it (R054), and there
            // may be millions to do: this pass through the block is not compared.
            if alone.rip == at && alone.reg[cpu::RCX] != count {
                whole = false;
                break;
            }
        }
        let written = m.undo_writes();
        whole.then_some((alone, written))
    }

    fn timed_from_cache(&mut self, rip: u64, m: &mut Mem) -> bool {
        if !self.timed {
            return self.from_cache(rip, m);
        }
        let start = std::time::Instant::now();
        let made = self.from_cache(rip, m);
        self.stats.making += start.elapsed().as_nanos() as u64;
        made
    }

    /// What goes with a block that is dropped: the jumps rewritten to come to it go
    /// to their own ways out again, its landings are forgotten, and the pages it
    /// held are held by one block fewer.
    fn unhook(&mut self, id: usize) {
        for (site, unjoined) in std::mem::take(&mut self.blocks[id].incoming) {
            let words = ((unjoined as i64 - site as i64) / 4) as i32;
            // A conditional jump made to come here (R195) is put back as one.
            let now = unsafe { (site as *const u32).read() };
            // (An unjoined way out is a `bl`: R228.)
            let back = if now & 0xff00_0010 == 0x5400_0000 { a64::b_cond_bits(now & 15, words) } else { a64::bl(words) };
            unsafe { self.code.rewrite(site as *const u8, back) };
        }
        // Its landings are of calls that are no longer there.
        for (next, pad) in std::mem::take(&mut self.blocks[id].pads) {
            if self.pads.get(&next) == Some(&pad) {
                self.pads.remove(&next);
            }
            let place = &mut self.table[Self::place(self.table.len(), next)];
            if *place == [next, pad] {
                *place = [u64::MAX, self.miss];
            }
        }
        let (from, to) = self.blocks[id].guest;
        // (A block that is not guarded was not counted. It goes with the rest of
        // its host page all the same: more than is needed, never less.)
        let counted = if self.blocks[id].guarded { from & !(PAGE - 1)..to } else { 0..0 };
        for page in counted.step_by(PAGE as usize) {
            if let Some(n) = self.holds.get_mut(&page) {
                *n -= 1;
                if *n == 0 {
                    self.holds.remove(&page);
                }
            }
        }
    }

    /// Drops the one block `id`, which begins at `first`: it is no longer found, by
    /// the map or by generated code, and is made again when arrived at (R271). Its
    /// pages stay marked as code's: other blocks may lie in them.
    fn drop_block(&mut self, first: u64, id: usize) {
        if !matches!(self.places.get(&first), Some(&Place::Block(at)) if at == id) {
            return;
        }
        self.places.remove(&first);
        let place = &mut self.table[Self::place(self.table.len(), first)];
        if place[0] == first {
            *place = [u64::MAX, self.miss];
        }
        self.unhook(id);
    }

    fn timed_make(&mut self, rip: u64, m: &mut Mem) -> bool {
        if !self.timed {
            return self.make(rip, m);
        }
        let start = std::time::Instant::now();
        let made = self.make(rip, m);
        self.stats.making += start.elapsed().as_nanos() as u64;
        made
    }

    /// Translates the block at `rip` and keeps it. False if nothing was made.
    fn make(&mut self, rip: u64, m: &mut Mem) -> bool {
        let page = m.host_pages(rip, rip + 1).0;
        if self.writes.get(&page).is_some_and(|&n| n >= GIVEN_UP) {
            self.failed = 1;
            return false;
        }
        let Some(built) = translate::translate_with(m, rip, self.check, self.ordered, &self.refused, &self.given_up, &mut self.spare) else {
            self.failed = 2;
            return false;
        };
        self.failed = 3;
        self.keep_block(rip, m, built, true)
    }

    /// The block at `rip` from the cache (ADR 0021), if one is kept there and the
    /// guest's bytes are what it was made from.
    fn from_cache(&mut self, rip: u64, m: &mut Mem) -> bool {
        if self.check || translate::COUNTING.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        let page = m.host_pages(rip, rip + 1).0;
        if self.writes.get(&page).is_some_and(|&n| n >= GIVEN_UP) {
            return false;
        }
        let Some(built) = super::cache::find(super::cache::key(rip, self.ordered), m) else {
            return false;
        };
        // Made before the host refused one of its accesses: it would be refused
        // again (R271). And so would a run that was given up (R301).
        if self.holds_refused(&built) {
            return false;
        }
        self.stats.from_cache += 1;
        self.keep_block(rip, m, built, false)
    }

    /// Whether one of the block's instructions is among those refused (R271), or of a
    /// run given up (R301).
    fn holds_refused(&self, built: &Built) -> bool {
        let holds = |of: &translate::Refused| !of.is_empty() && built.starts.iter().any(|&(_, at)| of.contains(&at));
        holds(&self.refused) || holds(&self.given_up)
    }

    /// Keeps a block: its code written, its lookups, landings and pages set up.
    /// `fresh` if it was just translated (and not taken from the cache): then it is
    /// kept for the next process too, if a cache is in use and the guest may not
    /// write its code.
    fn keep_block(&mut self, rip: u64, m: &mut Mem, built: Built, fresh: bool) -> bool {
        // What the block rests on: its own instructions, and what was read past them
        // to leave a record of the flags unwritten. A store to any of it forgets it.
        let (from, to) = built.seen.map_or((rip, built.end), |(lo, hi)| (lo.min(rip), hi.max(built.end)));
        // Whether the guest may write any page of it (ADR 0016), asked once (R087).
        let guarded = m.guest_may_write(from & !(PAGE - 1), to.next_multiple_of(PAGE));
        if fresh && !guarded && super::cache::on() && !self.check && !self.holds_refused(&built) {
            super::cache::keep(super::cache::key(rip, self.ordered), rip, &built, m);
        }
        let Built { mut words, starts, end, pads, lookups, counted, body, read, far, runs, .. } = built;
        if std::env::var_os("R64M_JIT_DUMP").is_some() {
            // For looking at what was made: each block's address, its instructions'
            // addresses, and its code as words an assembler can be given.
            eprintln!("block {rip:#x}..{end:#x} guest {:x?}", starts.iter().map(|s| s.1).collect::<Vec<_>>());
            eprintln!("{}", words.iter().map(|w| format!(".inst {w:#010x}")).collect::<Vec<_>>().join("\n"));
        }
        // Its lookups take as many bits as the table has now.
        let bits = self.table.len().trailing_zeros();
        if bits != TABLE_BITS {
            for &at in &lookups {
                words[at as usize] = translate::lookup_word(bits);
            }
        }
        // What leaves for r64m is written away from the code that runs (R228).
        let far = if APART.load(std::sync::atomic::Ordering::Relaxed) { far as usize } else { words.len() };
        let code = match self.code.append_apart(&words, far) {
            Some(code) => code,
            None => {
                self.empty(m);
                match self.code.append_apart(&words, far) {
                    Some(code) => code,
                    None => return false,
                }
            }
        };
        self.lookups.extend(lookups.iter().map(|&at| code as u64 + 4 * at as u64));
        // With `--jit-count`: what each of its instructions is and how long its code is.
        if let Some((entry, exits, less)) = counted {
            let lens = (0..starts.len()).map(|i| starts.get(i + 1).map_or(body, |n| n.0) - starts[i].0 - less[i]).collect();
            let kinds = starts.iter().map(|&(_, at)| key_of(m, at)).collect();
            self.counted.push(Counted { entry, exits, lens, kinds });
        }
        // If the guest may write any page of what the block rests on, the host pages
        // those lie in may not be written from now, and are counted as holding code
        // (ADR 0016: what the guest may not write needs no guard).
        let pages = m.host_pages(from, to);
        for page in (from & !(PAGE - 1)..to).step_by(PAGE as usize) {
            self.known.insert(page);
        }
        if guarded {
            if m.mark_code(pages.0, pages.1, true).is_err() {
                return false;
            }
            for page in (from & !(PAGE - 1)..to).step_by(PAGE as usize) {
                *self.holds.entry(page).or_insert(0) += 1;
            }
        }
        if self.places.insert(rip, Place::Block(self.blocks.len())).is_none() {
            self.know(rip);
        }
        // A return to one of this block's calls is to find the landing after that
        // call, not the block at the address: from now on, and where the table
        // already says the block. A call that another block holds too (blocks
        // overlap) keeps the landing it has: this block's `bl` is made a jump to
        // that block's, so that what the host remembers at the call is where the
        // return will go. (The two are forgotten together: both have the call's
        // instruction, and blocks go by the page.)
        let mut own = Vec::new();
        for &(word, next) in &pads {
            let bl = code as u64 + 4 * word as u64;
            match self.pads.get(&next) {
                Some(&landing) => unsafe { self.code.rewrite(bl as *const u8, a64::b(((landing - 4) as i64 - bl as i64) as i32 / 4)) },
                None => {
                    self.pads.insert(next, bl + 4);
                    own.push((next, bl + 4));
                    let place = &mut self.table[Self::place(self.table.len(), next)];
                    if place[0] == next && !self.check {
                        place[1] = bl + 4;
                    }
                }
            }
        }
        // (With no room kept for more: there will be none.)
        own.shrink_to_fit();
        let kept = starts.iter().map(|&(word, at)| (word, (at - rip) as u32)).collect();
        self.blocks.push(Block { code, starts: kept, first: rip, pages, guest: (from, to), guarded, incoming: Vec::new(), pads: own, runs: runs.into() });
        self.stats.blocks += 1;
        if fresh {
            self.stats.translated += self.blocks.last().map_or(0, |b| b.starts.len() as u64);
        }
        // Its vectors are the next translation's (R201).
        self.spare.back(words, starts, read, pads, lookups);
        if SAY_MEMORY.load(std::sync::atomic::Ordering::Relaxed) && self.blocks.len().is_multiple_of(2000) {
            self.say_memory();
        }
        true
    }

    /// What this thread's blocks hold, part by part, in bytes (`--jit-memory`): the
    /// code written, what is kept about each block, each map, and the table. A map's
    /// own cost is taken as its room times an entry's size and a byte of control.
    fn say_memory(&self) {
        use std::mem::size_of;
        let code = (self.code.used() * 4) as u64;
        let away = (self.code.away() * 4) as u64;
        let records = (self.blocks.capacity() * size_of::<Block>()) as u64;
        let starts: u64 = self.blocks.iter().map(|b| (b.starts.len() * size_of::<(u32, u32)>()) as u64).sum();
        let instructions: u64 = self.blocks.iter().map(|b| b.starts.len() as u64).sum();
        let incoming: u64 = self.blocks.iter().map(|b| (b.incoming.capacity() * 16) as u64).sum();
        let pads: u64 = self.blocks.iter().map(|b| (b.pads.capacity() * 16) as u64).sum();
        // The allocator's own for each vector that holds anything: taken as 16 bytes.
        let pieces = self.blocks.iter().map(|b| (!b.starts.is_empty()) as u64 + (b.incoming.capacity() != 0) as u64 + (b.pads.capacity() != 0) as u64).sum::<u64>();
        let places = (self.places.capacity() * (size_of::<(u64, Place)>() + 1)) as u64;
        let pad_map = (self.pads.capacity() * 17) as u64;
        let holds = (self.holds.capacity() * 13) as u64 + (self.writes.capacity() * 10) as u64;
        let known = (self.known.len() * 12) as u64;
        let table = (self.table.len() * 32 + self.lookups.capacity() * 8) as u64;
        let all = code + records + starts + incoming + pads + pieces * 16 + places + pad_map + holds + known + table;
        eprintln!(
            "r64m: memory of thread {}: {} blocks, {} guest instructions, {} places known; code {code} (of it {away} away from the blocks), block records {records}, starts {starts}, incoming {incoming}, pads {pads}, {pieces} vectors, places {places}, pad map {pad_map}, pages {holds}, known {known}, table {table}; in all {all}",
            crate::sys::thread_number(),
            self.blocks.len(),
            instructions,
            self.places.len(),
        );
    }

    /// Forgets every block with an instruction in the host page that holds `addr`, and
    /// lets the page be written again. The jumps that were rewritten to come to those
    /// blocks go to their own ways out again.
    fn forget(&mut self, addr: u64, m: &mut Mem) {
        // The other threads are told: their blocks from this page may be of what is
        // no longer there.
        self.writes_seen = m.wrote_guarded();
        let start = self.drop_page(addr, m);
        *self.writes.entry(start).or_insert(0) += 1;
        self.stats.forgotten += 1;
    }

    /// Notes that something is known of the page `rip` is in.
    fn know(&mut self, rip: u64) {
        self.known.insert(rip & !(PAGE - 1));
    }

    /// The guest's pages `[start, end)` were unmapped, mapped anew or given another
    /// protection: what was made from them, or learnt of addresses in them, is of
    /// what is no longer there. (It may be made again: if the pages can now be
    /// written, guarded; ADR 0016, point 2.)
    pub fn guest_changed(&mut self, start: u64, end: u64, m: &mut Mem) {
        // Nearly always nothing is known of those pages: memory for data.
        if self.known.range(start & !(PAGE - 1)..end).next().is_none() {
            return;
        }
        let mut pages: Vec<u64> = self
            .places
            .values()
            .filter_map(|place| match place {
                Place::Block(id) => {
                    let block = &self.blocks[*id];
                    (block.guest.0 < end && start < block.guest.1).then_some(block.pages.0)
                }
                _ => None,
            })
            .collect();
        pages.sort();
        pages.dedup();
        for page in pages {
            self.drop_page(page, m);
        }
        self.places.retain(|rip, place| matches!(place, Place::Block(_)) || *rip < start || *rip >= end);
        self.from = 0;
    }

    /// Drops every block with an instruction in the host page that holds `addr`; the
    /// page's start is given back.
    fn drop_page(&mut self, addr: u64, m: &mut Mem) -> u64 {
        let (start, end) = m.host_pages(addr, addr + 1);
        let blocks = &self.blocks;
        // A block that reaches into the page from a neighbour keeps the neighbour
        // marked: only this page is let go, and only blocks that touch it are dropped.
        let mut dropped = Vec::new();
        let (table, miss) = (&mut self.table, self.miss);
        self.places.retain(|rip, place| match *place {
            Place::Block(id) => {
                let (from, to) = blocks[id].pages;
                let kept = to <= start || from >= end;
                if !kept {
                    dropped.push(id);
                    // (Gone from the map: to be arrived at as often again before it is
                    // made again.) And not to be found by generated code.
                    let place = &mut table[Self::place(table.len(), *rip)];
                    if place[0] == *rip {
                        *place = [u64::MAX, miss];
                    }
                }
                kept
            }
            // What was learnt of an address in the page was learnt of code that is
            // being written over.
            _ => *rip < start || *rip >= end,
        });
        for id in dropped {
            self.unhook(id);
        }
        // A block of a neighbouring host page may reach into this one and was dropped
        // with the rest: its other page stays marked until it is written, which is
        // more than is needed and never less.
        let _ = m.mark_code(start, end, false);
        start
    }

    /// Forgets all generated code: the piece of memory is full.
    fn empty(&mut self, m: &mut Mem) {
        for block in self.blocks.iter().filter(|b| b.guarded) {
            let _ = m.mark_code(block.pages.0, block.pages.1, false);
        }
        self.blocks.clear();
        // (The blocks are counted from nothing again: every one made from here
        // on is made knowing what was refused.)
        self.refused_when.values_mut().for_each(|made| *made = 0);
        self.pads.clear();
        self.places.clear();
        self.known.clear();
        self.holds.clear();
        self.from = 0;
        self.code.empty();
        self.lookups.clear();
        self.clear_table();
        self.stats.emptied += 1;
    }
}

/// The conditional jump whose way taken is the branch at `site` alone, which goes,
/// until it is joined, to the code at `unjoined` that hands its address over
/// (R195): that code says how many words before the branch the jump is, by a MOVZ
/// to the zero register after its first instruction. Held to being a `b.cond` that goes to the
/// branch.
fn jump_to(site: u64, unjoined: u64) -> Option<u64> {
    let said = unsafe { ((unjoined + 4) as *const u32).read() };
    if said & 0xffe0_001f != 0xd280_001f {
        return None;
    }
    let jump = site - 4 * (said >> 5 & 0xffff) as u64;
    let w = unsafe { (jump as *const u32).read() };
    (w & 0xff00_0010 == 0x5400_0000 && jump.wrapping_add((((w << 8) as i32 >> 13) as i64 * 4) as u64) == site).then_some(jump)
}

/// What an instruction is counted under for `--jit-why`: its prefixes and opcode
/// (two bytes behind 0Fh, three behind 0F 38h and 0F 3Ah), and for the opcodes that
/// are groups the ModRM byte's field, as a byte of its own. One behind VEX is `c4`,
/// its map (1 for 0Fh, 2 for 0F 38h, 3 for 0F 3Ah), its prefix (0 none, 1 66h, 2 F3h,
/// 3 F2h) with 10h added when it is of 256 bits, and its opcode, whichever of the
/// two prefixes it was written with.
fn key_of(m: &Mem, rip: u64) -> Vec<u8> {
    let (code, have) = m.code_at(rip);
    let bytes = unsafe { std::slice::from_raw_parts(code, have) };
    let mut key = Vec::new();
    let mut i = 0;
    while i < bytes.len() && matches!(bytes[i], 0x26 | 0x2e | 0x36 | 0x3e | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3) {
        key.push(bytes[i]);
        i += 1;
    }
    // REX is left out but for its W, which is another instruction.
    if i < bytes.len() && bytes[i] & 0xf0 == 0x40 {
        if bytes[i] & 8 != 0 {
            key.push(0x48);
        }
        i += 1;
    }
    let Some(&op) = bytes.get(i) else { return key };
    if matches!(op, 0xc4 | 0xc5) {
        let (map, last, at) = match (op, bytes.get(i + 1), bytes.get(i + 2)) {
            (0xc5, Some(&b), _) => (1, b, i + 2),
            (0xc4, Some(&a), Some(&b)) => (a & 0x1f, b, i + 3),
            _ => return vec![op],
        };
        let Some(&op) = bytes.get(at) else { return vec![0xc4] };
        key.extend([0xc4, map, last & 3 | (last & 4) << 2, op]);
        if map == 1 && matches!(op, 0xae | 0x71..=0x73) {
            if let Some(&modrm) = bytes.get(at + 1) {
                key.push(0xf8 | modrm >> 3 & 7);
            }
        }
        return key;
    }
    key.push(op);
    i += 1;
    if op == 0x0f {
        if let Some(&b) = bytes.get(i) {
            key.push(b);
            i += 1;
            if matches!(b, 0x38 | 0x3a) {
                key.extend(bytes.get(i));
                i += 1;
            }
        }
    }
    let group = match key[key.len() - 1] {
        0x80..=0x83 | 0xc0 | 0xc1 | 0xd0..=0xd3 | 0xf6 | 0xf7 | 0xfe | 0xff if key.len() < 2 || key[key.len() - 2] != 0x0f => true,
        0xae | 0xba | 0xc7 | 0x71..=0x73 if key.len() >= 2 && key[key.len() - 2] == 0x0f => true,
        _ => false,
    };
    if group {
        if let Some(&modrm) = bytes.get(i) {
            key.push(0xf8 | modrm >> 3 & 7);
        }
    }
    key
}

/// What differs between the CPU as the interpreter left it (`want`) and as the block
/// did, and between what the interpreter wrote and what is in memory now.
fn differs(want: &Cpu, got: &Cpu, written: &[(u64, Vec<u8>)], m: &Mem) -> Option<String> {
    const NAMES: [&str; 16] = [
        "RAX", "RCX", "RDX", "RBX", "RSP", "RBP", "RSI", "RDI", "R8", "R9", "R10", "R11", "R12",
        "R13", "R14", "R15",
    ];
    let mut said = Vec::new();
    for i in 0..16 {
        if want.reg[i] != got.reg[i] {
            said.push(format!("{} {:#x} -> {:#x}", NAMES[i], want.reg[i], got.reg[i]));
        }
    }
    for (name, a, b) in [("RIP", want.rip, got.rip), ("RFLAGS", want.rflags, got.rflags), ("the count", want.steps, got.steps)] {
        if a != b {
            said.push(format!("{name} {a:#x} -> {b:#x}"));
        }
    }
    for i in 0..16 {
        let (a, b) = (&want.xmm[2 * i..2 * i + 2], &got.xmm[2 * i..2 * i + 2]);
        if a != b {
            said.push(format!("XMM{i} {:016x}{:016x} -> {:016x}{:016x}", a[1], a[0], b[1], b[0]));
        }
    }
    // The upper halves: an instruction behind VEX in a block makes one zero (R123).
    for i in 0..16 {
        let (a, b) = (&want.ymm[2 * i..2 * i + 2], &got.ymm[2 * i..2 * i + 2]);
        if a != b {
            said.push(format!("the upper half of YMM{i} {:016x}{:016x} -> {:016x}{:016x}", a[1], a[0], b[1], b[0]));
        }
    }
    // MXCSR, but for its flag for a denormal operand: the host has no such flag for
    // a block's arithmetic to raise, and blocks do not raise it (ADR 0015; R116).
    const DENORMAL: u32 = 2;
    if want.mxcsr & !DENORMAL != got.mxcsr & !DENORMAL {
        said.push(format!("MXCSR {:#x} -> {:#x}", want.mxcsr, got.mxcsr));
    }
    // The x87 (ADR 0027), and whether it is in use. (Not the other parts: a block
    // that loads the XMM registers marks them whatever it then does, R114.)
    if want.x87.fx_get() != got.x87.fx_get() {
        said.push(format!("the x87 {:x?} -> {:x?}", want.x87.fx_get(), got.x87.fx_get()));
    }
    if want.in_use & 1 != got.in_use & 1 {
        said.push(format!("the x87 in use {} -> {}", want.in_use & 1, got.in_use & 1));
    }
    // What the interpreter left at each place it wrote: the last write to a byte is
    // the one that stands, so they are laid over one another in their order.
    let mut bytes: HashMap<u64, u8> = HashMap::new();
    for (addr, new) in written {
        for (i, b) in new.iter().enumerate() {
            bytes.insert(addr + i as u64, *b);
        }
    }
    let mut wrong: Vec<u64> = bytes.iter().filter(|&(&a, &b)| m.read_u8(a) != Ok(b)).map(|(&a, _)| a).collect();
    wrong.sort();
    if let Some(first) = wrong.first() {
        said.push(format!("memory at {first:#x}: {:#x} -> {:?} ({} bytes differ)", bytes[first], m.read_u8(*first), wrong.len()));
    }
    if said.is_empty() { None } else { Some(format!("the interpreter -> the block: {}", said.join(", "))) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{RAX, RBX, RDX, RSI};
    use crate::jit::a64;
    use crate::jit::translate::translate;
    use crate::mem::{R, W, X};

    const CODE: u64 = 0x40_0000;
    const DATA: u64 = 0x60_0000;

    /// A guest's memory with `code` at `CODE` (to be run, not written) and a page of
    /// data at `DATA` that begins with `data`.
    fn guest(code: &[u8], data: &[u8]) -> Mem {
        let mut m = Mem::reserve().unwrap();
        let len = (code.len() as u64).next_multiple_of(4096);
        m.map(CODE, len, R | W).unwrap();
        m.write_bytes(CODE, code).unwrap();
        m.protect(CODE, len, R | X).unwrap();
        m.map(DATA, 4096, R | W).unwrap();
        m.write_bytes(DATA, data).unwrap();
        m
    }

    /// Runs from `rip` to the next SYSCALL twice from the same beginning: by the
    /// interpreter alone, and by blocks made at once and each checked against the
    /// interpreter. Both must end the same; the CPU is given back.
    fn both(jit: &mut Jit, m: &mut Mem, rip: u64, set: &dyn Fn(&mut Cpu)) -> Cpu {
        let mut alone = Cpu::new(rip, DATA + 4096);
        set(&mut alone);
        m.log_writes();
        while cpu::step(&mut alone, m).unwrap_or_else(|stop| panic!("the interpreter runs it: {stop:?} at {:#x}", alone.rip)) != Step::Syscall {}
        let wrote = m.undo_writes();

        let mut c = Cpu::new(rip, DATA + 4096);
        set(&mut c);
        match jit.run(&mut c, m) {
            Event::Syscall => {}
            Event::Stop(stop) => panic!("at {rip:#x}: stopped: {stop:?}"),
            Event::Signal => panic!("at {rip:#x}: a signal, which no test sends"),
            Event::Differs(what) => panic!("at {rip:#x}: {what}"),
        }
        if let Some(what) = differs(&alone, &c, &wrote, m) {
            panic!("at {rip:#x}, the whole run: {what}");
        }
        c
    }

    /// One program, by blocks each checked and then, from the beginning again in a
    /// memory of its own, by blocks joined to one another; and it must have been run
    /// by at least one block. What comes back is the joined run's.
    fn checked(code: &[u8], data: &[u8], set: &dyn Fn(&mut Cpu)) -> (Cpu, Mem) {
        let mut m = guest(code, data);
        let mut jit = Jit::new(true, 1).unwrap();
        both(&mut jit, &mut m, CODE, set);
        assert!(jit.stats.checked >= 1, "no block was run for {code:02x?}");
        let mut m = guest(code, data);
        let mut jit = Jit::new(false, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE, set);
        assert!(jit.stats.entered >= 1);
        (c, m)
    }

    #[test]
    fn every_condition_after_every_kind_of_flags() {
        // (rax, rbx): what makes each flag come out both ways, at both widths.
        let pairs: &[(u64, u64)] = &[
            (0, 0), (1, 2), (2, 1), (5, 5), (0x7fff_ffff, 1), (0x8000_0000, 1), (0xffff_ffff, 1),
            (0x8000_0000, 0x8000_0000), (0x7fff_ffff, 0xffff_ffff), (1, 0xffff_ffff),
            (0x7fff_ffff_ffff_ffff, 1), (1 << 63, 1), (u64::MAX, 1), (u64::MAX, u64::MAX),
            (1 << 63, 1 << 63), (0x7fff_ffff_ffff_ffff, u64::MAX), (3, 0x1_0000_0003), (0xf0, 0x0f),
        ];
        // op r/m, r with RAX the operand and RBX the register: ADD, OR, AND, SUB, XOR,
        // CMP, TEST.
        let ops = [0x01u8, 0x09, 0x21, 0x29, 0x31, 0x39, 0x85];
        // Every program one after another in one memory, each at its own address:
        //   op; jcc taken; mov edx, 1; jmp end; taken: mov edx, 2; end: syscall
        // (RDX, since SYSCALL itself writes RCX.)
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for op in ops {
            for wide in [false, true] {
                for cc in 0..16u8 {
                    programs.push(CODE + code.len() as u64);
                    if wide {
                        code.push(0x48);
                    }
                    code.extend([op, 0xd8, 0x70 | cc, 7, 0xba, 1, 0, 0, 0, 0xeb, 5, 0xba, 2, 0, 0, 0, 0x0f, 0x05]);
                }
            }
        }
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(true, 1).unwrap();
        // And the same by blocks joined to one another, in a memory of their own.
        let mut joined_m = guest(&code, &[]);
        let mut joined = Jit::new(false, 1).unwrap();
        let mut taken = 0;
        for &(a, b) in pairs {
            for &rip in &programs {
                let set = |c: &mut Cpu| {
                    c.reg[RAX] = a;
                    c.reg[RBX] = b;
                };
                let c = both(&mut jit, &mut m, rip, &set);
                taken += (c.reg[RDX] == 2) as u32;
                assert_eq!(both(&mut joined, &mut joined_m, rip, &set).reg[RDX], c.reg[RDX]);
            }
        }
        // The ways out of the programs' blocks were joined to the blocks they go to.
        assert!(joined.stats.joined > 0);
        let all = (pairs.len() * programs.len()) as u32;
        // Both ways were gone, and often: a condition and its opposite are each other's.
        assert_eq!(taken * 2, all);
        // Every program whose jump is translated ran as a block each time: all but
        // those on parity, and "below or equal" after an addition.
        let (per_op, parity, add_be) = (2 * 16, 7 * 2 * 2, 2 * 2);
        assert_eq!(programs.len(), 7 * per_op);
        let whole = (programs.len() - parity - add_be) * pairs.len();
        assert!(jit.stats.checked as usize >= whole, "{} blocks checked, {whole} looked for", jit.stats.checked);
    }

    #[test]
    fn comparisons_of_8_and_16_bits_before_every_condition() {
        // R210. CMP of 8 and 16 bits with a constant (the host's CMP of the operand
        // with its sign carried up), and CMP and TEST of registers whose record is
        // left for the jump: each before every condition, and before SETcc, CMOVcc,
        // ADC and SBB, which ask the host's flags too. RSI is DATA, where the operand
        // in memory is; RAX and RBX the registers.
        let compares: &[&[u8]] = &[
            &[0x3c, 0x00], &[0x3c, 0x01], &[0x3c, 0x7f], &[0x3c, 0x80], &[0x3c, 0xff], // cmp al, imm8
            &[0x80, 0xfb, 0x05], &[0x80, 0xfb, 0xfb], // cmp bl, 5; cmp bl, -5
            &[0x80, 0xfc, 0x80], &[0x80, 0xfc, 0x01], // cmp ah, imm8
            &[0x40, 0x80, 0xfe, 0x10], // cmp sil, 16
            &[0x80, 0x3e, 0x00], &[0x80, 0x3e, 0x7f], &[0x80, 0x3e, 0x80], &[0x80, 0x3e, 0xff], // cmp byte [rsi], imm8
            &[0x66, 0x83, 0x3e, 0x00], &[0x66, 0x83, 0x3e, 0x7f], &[0x66, 0x83, 0x3e, 0x80], &[0x66, 0x83, 0x3e, 0xff], // cmp word [rsi], imm8
            &[0x66, 0x83, 0xf8, 0x01], &[0x66, 0x83, 0xf8, 0xff], // cmp ax, imm8
            &[0x66, 0x3d, 0xff, 0x0f], &[0x66, 0x3d, 0x00, 0x10], &[0x66, 0x3d, 0x01, 0xf0], &[0x66, 0x3d, 0x00, 0xf0], // cmp ax, 4095; 4096; -4095; -4096
            &[0x66, 0x3d, 0x00, 0x80], &[0x66, 0x81, 0x3e, 0xff, 0x7f], // cmp ax, 8000h; cmp word [rsi], 7fffh
            &[0x38, 0xd8], &[0x3a, 0xc3], &[0x66, 0x39, 0xd8], &[0x38, 0xe3], // cmp al, bl; cmp al, bl; cmp ax, bx; cmp bl, ah
            &[0x84, 0xd8], &[0x66, 0x85, 0xd8], &[0xa8, 0x80], &[0xf6, 0xc3, 0x81], &[0x66, 0xa9, 0x00, 0x80], // test
        ];
        // What reads the flags after it, each leaving its answer in EDX:
        //   jcc taken; mov edx, 1; jmp end; taken: mov edx, 2; end: syscall
        //   mov edx, 0 (not XOR, which would set the flags); setcc dl; syscall
        //   mov edx, 1; mov ecx, 2; cmovcc edx, ecx; syscall     adc edx, 0; sbb edx, 0
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for compare in compares {
            for cc in 0..16u8 {
                programs.push(CODE + code.len() as u64);
                code.extend_from_slice(compare);
                code.extend([0x70 | cc, 7, 0xba, 1, 0, 0, 0, 0xeb, 5, 0xba, 2, 0, 0, 0, 0x0f, 0x05]);
                programs.push(CODE + code.len() as u64);
                code.extend([0xba, 0, 0, 0, 0]);
                code.extend_from_slice(compare);
                code.extend([0x0f, 0x90 | cc, 0xc2, 0x0f, 0x05]);
                programs.push(CODE + code.len() as u64);
                code.extend([0xba, 1, 0, 0, 0, 0xb9, 2, 0, 0, 0]);
                code.extend_from_slice(compare);
                code.extend([0x0f, 0x40 | cc, 0xd1, 0x0f, 0x05]);
            }
            for with_carry in [[0x83, 0xd2, 0x00], [0x83, 0xda, 0x00]] {
                programs.push(CODE + code.len() as u64);
                code.extend_from_slice(compare);
                code.extend(with_carry);
                code.extend([0x0f, 0x05]);
            }
        }
        // Operands at every edge of 8 and of 16 bits, with other bits above them.
        let values: &[u64] = &[0, 1, 5, 0x10, 0x7f, 0x80, 0x81, 0xfb, 0xff, 0x100, 0x0fff, 0x1000, 0x7fff, 0x8000, 0x8001, 0xf000, 0xf001, 0xffff, 0xdead_beef_0001_807f];
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(true, 1).unwrap();
        let mut joined_m = guest(&code, &[]);
        let mut joined = Jit::new(false, 1).unwrap();
        for (i, &a) in values.iter().enumerate() {
            let b = values[(i * 7 + 3) % values.len()];
            m.write_u64(DATA, a).unwrap();
            joined_m.write_u64(DATA, a).unwrap();
            for &rip in &programs {
                let set = |c: &mut Cpu| (c.reg[RAX], c.reg[RBX], c.reg[RSI]) = (a, b, DATA);
                let c = both(&mut jit, &mut m, rip, &set);
                assert_eq!(both(&mut joined, &mut joined_m, rip, &set).reg[RDX], c.reg[RDX], "at {:#x} with {a:#x}", rip - CODE);
            }
        }
        assert!(jit.stats.checked as usize >= programs.len() * values.len() / 2);

        // The comparison with a constant is the check of the address, the load with
        // its sign and the host's CMP, where the jump after it writes the record if
        // one is wanted; of a register, the sign carried up and the CMP. And a jump on
        // the sign or the overflow after it is not translated.
        let first = |code: &[u8]| {
            let b = translate(&guest(code, &[]), CODE, false).unwrap();
            b.starts[1].0 - b.starts[0].0
        };
        assert_eq!(first(&[0x80, 0x3e, 0x05, 0x74, 0x00, 0x31, 0xc0, 0x0f, 0x05]), 4); // cmp byte [rsi], 5; je; xor eax, eax
        assert_eq!(first(&[0x3c, 0x05, 0x74, 0x00, 0x31, 0xc0, 0x0f, 0x05]), 2); // cmp al, 5; je; xor eax, eax
        assert_eq!(first(&[0x66, 0x83, 0xf8, 0xff, 0x7c, 0x00, 0x31, 0xc0, 0x0f, 0x05]), 2); // cmp ax, -1; jl; xor eax, eax
        let words = |code: &[u8]| translate(&guest(code, &[]), CODE, false).map(|b| (b.starts.len(), b.body));
        assert_eq!(words(&[0x80, 0x3e, 0x05, 0x78, 0x00, 0x0f, 0x05]).map(|b| b.0), Some(1)); // ...; js
        assert_eq!(words(&[0x3c, 0x05, 0x70, 0x00, 0x0f, 0x05]).map(|b| b.0), Some(1)); // cmp al, 5; jo
    }

    #[test]
    fn a_block_that_begins_with_a_conditional_jump() {
        // R203. The flags are set in one block and asked in the next:
        //   op; jmp +0; jcc taken; mov edx, 1; jmp end; taken: mov edx, 2; end: syscall
        // with ADD, OR, AND, SUB, XOR, CMP and TEST of 8, 16, 32 and 64 bits and each
        // condition. The second block begins with the jump: its flags are made again
        // from the record the first left.
        let pairs: &[(u64, u64)] = &[
            (0, 0), (1, 2), (2, 1), (5, 5), (0x7f, 1), (0x80, 1), (0xff, 1), (0x80, 0x80), (0x7fff, 1), (0x8000, 1), (0xffff, 1),
            (0x7fff_ffff, 1), (0x8000_0000, 1), (0xffff_ffff, 1), (0x8000_0000, 0x8000_0000), (1, 0xffff_ffff),
            (0x7fff_ffff_ffff_ffff, 1), (1 << 63, 1), (u64::MAX, 1), (u64::MAX, u64::MAX), (3, 0x1_0000_0003), (0xf0, 0x0f),
            (0x1234_5600, 0xabcd_ef00), (0x1234_0000, 0xabcd_0000),
        ];
        let ops = [0x01u8, 0x09, 0x21, 0x29, 0x31, 0x39, 0x85];
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for op in ops {
            for bits in [8, 16, 32, 64] {
                for cc in 0..16u8 {
                    programs.push(CODE + code.len() as u64);
                    match bits {
                        8 => code.push(op - 1),
                        16 => code.extend([0x66, op]),
                        32 => code.push(op),
                        _ => code.extend([0x48, op]),
                    }
                    code.extend([0xd8, 0xeb, 0, 0x70 | cc, 7, 0xba, 1, 0, 0, 0, 0xeb, 5, 0xba, 2, 0, 0, 0, 0x0f, 0x05]);
                }
            }
        }
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let mut taken = 0;
        for &(a, b) in pairs {
            for &rip in &programs {
                let c = both(&mut jit, &mut m, rip, &|c: &mut Cpu| {
                    c.reg[RAX] = a;
                    c.reg[RBX] = b;
                });
                taken += (c.reg[RDX] == 2) as u32;
            }
        }
        assert_eq!(taken * 2, (pairs.len() * programs.len()) as u32);
        // The interpreter ran the jump only where the host's flags cannot say what
        // it asks (parity; "below or equal" after an addition), and once in each
        // program besides, before its second block was made.
        let (parity, add_be) = (7 * 4 * 2, 4 * 2);
        let most = (parity + add_be) * pairs.len() + programs.len();
        assert!(jit.stats.left_for_interpreter as usize <= most, "left for the interpreter {} times, {most} at the most", jit.stats.left_for_interpreter);

        // One jump reached from a comparison and from an addition, in turn: the
        // block supposes the first's record, and with the other's the jump is the
        // interpreter's. Both as the interpreter has them.
        //   a: cmp eax, ebx; jmp x     b: add eax, ebx; jmp x
        //   x: je taken; mov edx, 1; jmp end; taken: mov edx, 2; end: syscall
        let code = [0x39, 0xd8, 0xeb, 0x04, 0x01, 0xd8, 0xeb, 0x00, 0x74, 7, 0xba, 1, 0, 0, 0, 0xeb, 5, 0xba, 2, 0, 0, 0, 0x0f, 0x05];
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        for &(a, b) in pairs {
            for rip in [CODE, CODE + 4, CODE, CODE + 4] {
                both(&mut jit, &mut m, rip, &|c: &mut Cpu| {
                    c.reg[RAX] = a;
                    c.reg[RBX] = b;
                });
            }
        }
        assert!(jit.stats.left_for_interpreter as usize >= pairs.len());
    }

    #[test]
    fn a_block_that_begins_after_a_comparison_of_floats() {
        // R273. UCOMISD, COMISD, UCOMISS or COMISS in one block, and what asks its
        // flags begins the next: its flags are made again from the record, the two
        // numbers compared once more. With each condition:
        //   cmp; jmp +0; jcc taken; mov edx, 1; jmp end; taken: mov edx, 2; end: syscall
        //   cmp; jp +0; jcc taken; ...      (as compiled code has it: two jumps)
        //   cmp; jmp +0; cmovcc rdx, rcx; setcc r8b; syscall
        //   cmp; jmp +0; setcc r8b; cmovcc rdx, rcx; syscall
        use crate::cpu::RCX;
        let compares: [&[u8]; 4] = [&[0x66, 0x0f, 0x2e, 0xc1], &[0x66, 0x0f, 0x2f, 0xc1], &[0x0f, 0x2e, 0xc1], &[0x0f, 0x2f, 0xc1]];
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for (i, compare) in compares.iter().enumerate() {
            for cc in 0..16u8 {
                for between in [[0xeb, 0], [0x7a, 0]] {
                    programs.push((CODE + code.len() as u64, i < 2));
                    code.extend(*compare);
                    code.extend(between);
                    code.extend([0x70 | cc, 7, 0xba, 1, 0, 0, 0, 0xeb, 5, 0xba, 2, 0, 0, 0, 0x0f, 0x05]);
                }
                programs.push((CODE + code.len() as u64, i < 2));
                code.extend(*compare);
                code.extend([0xeb, 0, 0x48, 0x0f, 0x40 | cc, 0xd1, 0x41, 0x0f, 0x90 | cc, 0xc0, 0x0f, 0x05]);
                programs.push((CODE + code.len() as u64, i < 2));
                code.extend(*compare);
                code.extend([0xeb, 0, 0x41, 0x0f, 0x90 | cc, 0xc0, 0x48, 0x0f, 0x40 | cc, 0xd1, 0x0f, 0x05]);
            }
        }
        // Numbers: less, equal, greater, of both signs, zeros of both signs (which
        // are equal), infinities, a denormal.
        let numbers: &[(f64, f64)] = &[
            (1.0, 2.0), (2.0, 1.0), (1.5, 1.5), (-1.0, 1.0), (1.0, -1.0), (-2.0, -1.0), (-1.0, -2.0), (0.0, -0.0), (-0.0, 0.0),
            (f64::INFINITY, 1.0), (1.0, f64::INFINITY), (f64::NEG_INFINITY, f64::INFINITY), (f64::INFINITY, f64::INFINITY), (1e-40, 0.0), (-3.5, -3.5),
        ];
        let run = |jit: &mut Jit, m: &mut Mem, pairs: &[(f64, f64)]| {
            let mut outcomes = std::collections::HashSet::new();
            for &(a, b) in pairs {
                for &(rip, double) in &programs {
                    let c = both(jit, m, rip, &|c: &mut Cpu| {
                        let bits = |x: f64| if double { x.to_bits() } else { (x as f32).to_bits() as u64 | 0xdead_beef << 32 };
                        (c.xmm[0], c.xmm[2]) = (bits(a), bits(b));
                        c.reg[RCX] = 2;
                        c.reg[RDX] = 0x5555_6666_7777_8888;
                        c.reg[8] = 0xaaaa_bbbb_cccc_dddd;
                    });
                    outcomes.insert((c.reg[RDX], c.reg[8]));
                }
            }
            outcomes.len()
        };
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        jit.why = Some(Default::default());
        let seen = run(&mut jit, &mut m, numbers);
        // (Taken and not, by a jump; and by a CMOVcc with a SETcc.)
        assert_eq!(seen, 4, "the programs do not tell the conditions apart");
        // Once in each program at the most, before its second block was made: the
        // host's flags after a comparison of floats answer every condition.
        let first = jit.stats.left_for_interpreter;
        assert!(first as usize <= programs.len(), "left for the interpreter {first} times");
        run(&mut jit, &mut m, numbers);
        assert_eq!(jit.stats.left_for_interpreter, first, "a block that begins after a comparison of floats was left");
        // And the interpreter ran nothing but each program's SYSCALL: what asks
        // the flags begins a block every time.
        let ran: Vec<_> = jit.why.as_ref().unwrap().keys().filter(|k| k[..] != [0x0f, 0x05]).collect();
        assert!(ran.is_empty(), "the interpreter ran {ran:02x?}");
        // With one that is not a number too (R304): the comparison says what x86's
        // says of it, a signalling one among them, and the flags made again are
        // 0111. All as the interpreter has it,
        // MXCSR too, and no block is left.
        let nans: &[(f64, f64)] = &[
            (f64::NAN, 1.0),
            (1.0, f64::NAN),
            (f64::NAN, f64::NAN),
            (f64::from_bits(0x7ff4_0000_0000_0001), 1.0),
            (1.0, f64::from_bits(0xfff4_0000_0000_0001)),
            (-f64::NAN, f64::from_bits(0x7ff4_0000_0000_0001)),
            (f64::INFINITY, f64::NAN),
        ];
        run(&mut jit, &mut m, nans);
        assert_eq!(jit.stats.left_for_interpreter, first);
        run(&mut jit, &mut m, numbers);
        assert_eq!(jit.stats.left_for_interpreter, first);
        // What is not a number first: the blocks suppose no record, and with one
        // the instruction is the interpreter's. And each block checked as it is
        // made, numbers first.
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        run(&mut jit, &mut m, nans);
        run(&mut jit, &mut m, numbers);
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(true, 1).unwrap();
        run(&mut jit, &mut m, numbers);
        run(&mut jit, &mut m, nans);
        assert!(jit.stats.checked as usize >= programs.len());
        // One jump reached from a comparison of doubles, of singles and of whole
        // numbers in turn: the block supposes the first's record.
        //   a: ucomisd xmm0, xmm1; jmp x   b: ucomiss xmm0, xmm1; jmp x   c: cmp eax, ebx; jmp x
        //   x: ja taken; mov edx, 1; jmp end; taken: mov edx, 2; end: syscall
        let code = [0x66, 0x0f, 0x2e, 0xc1, 0xeb, 0x09, 0x0f, 0x2e, 0xc1, 0xeb, 0x04, 0x39, 0xd8, 0xeb, 0x00, 0x77, 7, 0xba, 1, 0, 0, 0, 0xeb, 5, 0xba, 2, 0, 0, 0, 0x0f, 0x05];
        for order in [[0u64, 6, 11], [6, 11, 0], [11, 0, 6]] {
            let mut m = guest(&code, &[]);
            let mut jit = Jit::new(false, 1).unwrap();
            for round in 0..3 {
                for at in order {
                    // As doubles 2 and 1; as singles their lower halves, which
                    // are a small number and a larger one.
                    let c = both(&mut jit, &mut m, CODE + at, &|c: &mut Cpu| {
                        (c.xmm[0], c.xmm[2]) = (2f64.to_bits() | 1, 1f64.to_bits() | 0x4000_0000);
                        (c.reg[RAX], c.reg[RBX]) = (round, 1);
                    });
                    let above = match at {
                        0 => true,
                        6 => false,
                        _ => round > 1,
                    };
                    assert_eq!(c.reg[RDX], if above { 2 } else { 1 }, "from {at} in round {round}");
                }
            }
        }
    }

    #[test]
    fn a_block_that_begins_with_a_cmov_or_a_setcc() {
        // R260. As R203's, with what asks the flags a CMOVcc or a SETcc, in both
        // orders (the second of the two is answered by the flags the first had made
        // again):
        //   op; jmp +0; cmovcc rdx, rcx; setcc r8b; syscall
        //   op; jmp +0; setcc r8b; cmovcc rdx, rcx; syscall
        use crate::cpu::RCX;
        let pairs: &[(u64, u64)] = &[
            (0, 0), (1, 2), (2, 1), (5, 5), (0x7f, 1), (0x80, 1), (0xff, 1), (0x80, 0x80), (0x7fff, 1), (0x8000, 1), (0xffff, 1),
            (0x7fff_ffff, 1), (0x8000_0000, 1), (0xffff_ffff, 1), (0x8000_0000, 0x8000_0000), (1, 0xffff_ffff),
            (0x7fff_ffff_ffff_ffff, 1), (1 << 63, 1), (u64::MAX, 1), (u64::MAX, u64::MAX), (3, 0x1_0000_0003), (0xf0, 0x0f),
        ];
        let ops = [0x01u8, 0x09, 0x21, 0x29, 0x31, 0x39, 0x85];
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for op in ops {
            for bits in [8, 16, 32, 64] {
                for cc in 0..16u8 {
                    for cmov_first in [true, false] {
                        programs.push(CODE + code.len() as u64);
                        match bits {
                            8 => code.push(op - 1),
                            16 => code.extend([0x66, op]),
                            32 => code.push(op),
                            _ => code.extend([0x48, op]),
                        }
                        code.extend([0xd8, 0xeb, 0]);
                        let (cmov, set) = ([0x48, 0x0f, 0x40 | cc, 0xd1], [0x41, 0x0f, 0x90 | cc, 0xc0]);
                        if cmov_first {
                            code.extend(cmov);
                            code.extend(set);
                        } else {
                            code.extend(set);
                            code.extend(cmov);
                        }
                        code.extend([0x0f, 0x05]);
                    }
                }
            }
        }
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        jit.why = Some(Default::default());
        let mut moved = 0;
        for &(a, b) in pairs {
            for &rip in &programs {
                let c = both(&mut jit, &mut m, rip, &|c: &mut Cpu| {
                    c.reg[RAX] = a;
                    c.reg[RBX] = b;
                    c.reg[RCX] = 0x1111_2222_3333_4444;
                    c.reg[RDX] = 0x5555_6666_7777_8888;
                    c.reg[8] = 0xaaaa_bbbb_cccc_dddd;
                });
                let set = c.reg[8] & 0xff;
                assert!(set < 2 && c.reg[8] >> 8 == 0xaaaa_bbbb_cccc_dddd >> 8, "r8 {:#x}", c.reg[8]);
                assert_eq!(c.reg[RDX] == 0x1111_2222_3333_4444, set == 1);
                moved += set as u32;
            }
        }
        assert_eq!(moved * 2, (pairs.len() * programs.len()) as u32);
        // The interpreter ran them only where the host's flags cannot say what is
        // asked (parity; "below or equal" after an addition): two instructions each
        // time; and at each program's first arrival besides.
        let (parity, add_be) = (7 * 4 * 2 * 2, 4 * 2 * 2);
        let most = (parity + add_be) * pairs.len() + programs.len();
        assert!(jit.stats.left_for_interpreter as usize <= most, "left for the interpreter {} times, {most} at the most", jit.stats.left_for_interpreter);
        // And a block began with them everywhere else: the interpreter ran no more
        // instructions than those (both where parity is asked; the first where
        // "below or equal" is asked after an addition, the second then has its flags
        // from RFLAGS) and each run's SYSCALL.
        let ran: u64 = jit.why.as_ref().unwrap().values().sum();
        let most = (programs.len() + 2 * parity + add_be) * pairs.len();
        assert!(ran as usize <= most, "the interpreter ran {ran} instructions, {most} at the most");
    }

    #[test]
    fn a_block_that_begins_with_the_flags_in_rflags() {
        // R260. No record of the flags (the interpreter ran what set them): a block
        // that begins with a conditional jump, a CMOVcc or a SETcc writes the host's
        // flags from RFLAGS. Every condition with every setting of CF, PF, ZF, SF
        // and OF:
        //   jcc taken; mov edx, 1; jmp end; taken: mov edx, 2; end: syscall
        //   cmovcc rdx, rcx; setcc r8b; syscall
        //   setcc r8b; cmovcc rdx, rcx; syscall
        use crate::cpu::RCX;
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for cc in 0..16u8 {
            programs.push(CODE + code.len() as u64);
            code.extend([0x70 | cc, 7, 0xba, 1, 0, 0, 0, 0xeb, 5, 0xba, 2, 0, 0, 0, 0x0f, 0x05]);
            programs.push(CODE + code.len() as u64);
            code.extend([0x48, 0x0f, 0x40 | cc, 0xd1, 0x41, 0x0f, 0x90 | cc, 0xc0, 0x0f, 0x05]);
            programs.push(CODE + code.len() as u64);
            code.extend([0x41, 0x0f, 0x90 | cc, 0xc0, 0x48, 0x0f, 0x40 | cc, 0xd1, 0x0f, 0x05]);
        }
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let settings: Vec<u64> = (0..32u64).map(|i| i & 1 | (i & 2) << 1 | (i & 4) << 4 | (i & 8) << 4 | (i & 16) << 7).collect();
        let mut yes = 0;
        for &f in &settings {
            for (i, &rip) in programs.iter().enumerate() {
                let c = both(&mut jit, &mut m, rip, &|c: &mut Cpu| {
                    c.rflags = c.rflags & !0x8d5 | f;
                    c.flag_rec = [0; 3];
                    c.reg[RCX] = 2;
                    c.reg[RDX] = 0x5555_6666_7777_8888;
                    c.reg[8] = 0xaaaa_bbbb_cccc_dddd;
                });
                yes += (c.reg[RDX] == 2) as u32;
                if i % 3 != 0 {
                    assert_eq!(c.reg[8] & 0xff == 1, c.reg[RDX] == 2);
                }
            }
        }
        assert_eq!(yes * 2, (settings.len() * programs.len()) as u32);
        // The interpreter ran them only for parity (two conditions, three programs,
        // two instructions in two of them), and at each program's first arrival.
        let most = 2 * 5 * settings.len() + programs.len();
        assert!(jit.stats.left_for_interpreter as usize <= most, "left for the interpreter {} times, {most} at the most", jit.stats.left_for_interpreter);
        assert!(jit.stats.entered as usize >= 14 * 3 * (settings.len() - 1));

        // One jump reached with no record and from a comparison, in turn: the block
        // supposes the first, and with the other's record the jump is the
        // interpreter's. Both as the interpreter has them.
        //   a: cmp eax, ebx; jmp x
        //   x: jbe taken; mov edx, 1; jmp end; taken: mov edx, 2; end: syscall
        let code = [0x39, 0xd8, 0xeb, 0x00, 0x76, 7, 0xba, 1, 0, 0, 0, 0xeb, 5, 0xba, 2, 0, 0, 0, 0x0f, 0x05];
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let mut turns = 0;
        for &f in &settings {
            for (a, b) in [(1u64, 2u64), (2, 1), (5, 5)] {
                for rip in [CODE + 4, CODE] {
                    both(&mut jit, &mut m, rip, &|c: &mut Cpu| {
                        c.rflags = c.rflags & !0x8d5 | f;
                        c.flag_rec = [0; 3];
                        c.reg[RAX] = a;
                        c.reg[RBX] = b;
                    });
                }
                turns += 1;
            }
        }
        assert!(jit.stats.left_for_interpreter as usize >= turns - 1);

        // A CMOVcc that a block begins with, its operand at memory the guest has
        // not: the fault is the instruction's, and nothing is changed.
        let code = [0x48, 0x0f, 0x46, 0x16, 0x0f, 0x05]; // cmovbe rdx, [rsi]
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let mut c = Cpu::new(CODE, DATA + 4096);
        c.rflags |= 0x41;
        c.reg[RSI] = DATA + 16384;
        let before = c.reg;
        let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
        assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(c.reg[RSI], Access::Read)));
        assert_eq!((c.reg, c.rip), (before, CODE));
        assert_eq!(jit.stats.faults, 1, "the block ran into it");
    }

    #[test]
    fn a_cmov_from_rsp() {
        // R260. `cmovcc r12, rsp` and `cmovcc r12d, esp`, in the block of what set
        // the flags and as the first of the next; RSP is as it was after it (the
        // push and the pop). Into RSP it is the interpreter's.
        //   cmp rax, rbx; [jmp +0;] cmovcc r12, rsp; push rax; pop rdx; syscall
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for cc in 0..16u8 {
            for rex in [0x4c, 0x44] {
                for apart in [false, true] {
                    programs.push(CODE + code.len() as u64);
                    code.extend([0x48, 0x39, 0xd8]);
                    if apart {
                        code.extend([0xeb, 0]);
                    }
                    code.extend([rex, 0x0f, 0x40 | cc, 0xe4, 0x50, 0x5a, 0x0f, 0x05]);
                }
            }
        }
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        jit.why = Some(Default::default());
        let pairs = [(0u64, 0u64), (1, 2), (2, 1), (1 << 63, 1), (u64::MAX, 1), (5, 5)];
        let mut moved = 0;
        for (a, b) in pairs {
            for &rip in &programs {
                let c = both(&mut jit, &mut m, rip, &|c: &mut Cpu| {
                    c.reg[RAX] = a;
                    c.reg[RBX] = b;
                    c.reg[12] = 0x1111_2222_3333_4444;
                });
                assert_eq!((c.reg[4], c.reg[RDX]), (DATA + 4096, a));
                moved += (c.reg[12] == DATA + 4096) as u32;
            }
        }
        assert_eq!(moved * 2, (pairs.len() * programs.len()) as u32);
        // The interpreter ran each run's SYSCALL, and the CMOVcc that asks parity.
        let ran: u64 = jit.why.as_ref().unwrap().values().sum();
        assert_eq!(ran as usize, (programs.len() + 2 * 2 * 2) * pairs.len());
        let block_of = |code: &[u8]| translate(&guest(code, &[]), CODE, false).map(|b| b.starts.len());
        assert_eq!(block_of(&[0x48, 0x39, 0xd8, 0x4c, 0x0f, 0x44, 0xe4, 0x0f, 0x05]), Some(2));
        assert_eq!(block_of(&[0x48, 0x39, 0xd8, 0x49, 0x0f, 0x44, 0xe4, 0x0f, 0x05]), Some(1)); // cmove rsp, r12
    }

    #[test]
    fn lea_of_every_form() {
        // R263. LEA's last sum is written into the register itself: every form of
        // the address (a base or none, an index at each scale or none, no constant,
        // one of a byte and one of four, and relative to RIP), at 32 and 64 bits,
        // into a register that is the base, the index, both or neither; RSP, RBP,
        // R12 and R13 as the base. Each as the interpreter has it.
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for wide in [false, true] {
            for dst in [0u8, 3, 1, 9] {
                for base in [None, Some(0u8), Some(3), Some(4), Some(5), Some(12), Some(13)] {
                    for index in [None, Some((1u8, 0u8)), Some((1, 2)), Some((3, 3)), Some((9, 1)), Some((0, 0))] {
                        for disp in [0i32, 8, -8, 0x1234, -0x12345, 0x7fff_0000] {
                            programs.push(CODE + code.len() as u64);
                            let (b, x) = (base.unwrap_or(5), index.map_or(4, |i| i.0));
                            let rex = 0x40 | (wide as u8) << 3 | (dst >> 3) << 2 | (x >> 3) << 1 | b >> 3;
                            if rex != 0x40 {
                                code.push(rex);
                            }
                            code.push(0x8d);
                            let sib = index.is_some() || b & 7 == 4 || base.is_none();
                            let m = match (base, disp) {
                                (None, _) => 0,
                                (Some(b), 0) if b & 7 != 5 => 0,
                                (_, -128..=127) => 1,
                                _ => 2,
                            };
                            code.push(m << 6 | (dst & 7) << 3 | if sib { 4 } else { b & 7 });
                            if sib {
                                code.push(index.map_or(0, |i| i.1) << 6 | (x & 7) << 3 | b & 7);
                            }
                            match m {
                                1 => code.push(disp as u8),
                                2 => code.extend(disp.to_le_bytes()),
                                _ if base.is_none() => code.extend(disp.to_le_bytes()),
                                _ => {}
                            }
                            code.extend([0x0f, 0x05]);
                        }
                    }
                }
            }
            // Relative to RIP.
            for dst in [0u8, 9] {
                programs.push(CODE + code.len() as u64);
                code.extend([0x40 | (wide as u8) << 3 | (dst >> 3) << 2, 0x8d, 0x05 | (dst & 7) << 3, 0x10, 0x32, 0x54, 0xf6, 0x0f, 0x05]);
            }
        }
        for check in [true, false] {
            let mut m = guest(&code, &[]);
            let mut jit = Jit::new(check, 1).unwrap();
            for seed in [3u64, 58] {
                for &rip in &programs {
                    both(&mut jit, &mut m, rip, &|c| {
                        for i in (0..16).filter(|&i| i != 4) {
                            c.reg[i] = telling(i as u64 + seed) ^ (i as u64) << 40;
                        }
                    });
                }
            }
            assert!(jit.stats.entered as usize >= 2 * programs.len());
        }
        // Said outright: one of the host's instructions for a base and an index,
        // for a base and a small constant; two with both.
        let words = |code: &[u8]| translate(&guest(code, &[]), CODE, false).unwrap().body;
        let nothing = words(&[0x90, 0x0f, 0x05]);
        assert_eq!(words(&[0x8d, 0x04, 0x18, 0x0f, 0x05]) - nothing, 1); // lea eax, [rax + rbx]
        assert_eq!(words(&[0x48, 0x8d, 0x43, 0x08, 0x0f, 0x05]) - nothing, 1); // lea rax, [rbx + 8]
        assert_eq!(words(&[0x48, 0x8d, 0x44, 0x8b, 0x08, 0x0f, 0x05]) - nothing, 2); // lea rax, [rbx + rcx*4 + 8]
    }

    #[test]
    fn rsp_is_held_from_one_block_to_the_next() {
        // R208. How many checks of an address (R143) a block has.
        let checks = |code: &[u8]| {
            let m = guest(code, &[]);
            let bits = m.size().trailing_zeros();
            let b = translate(&m, CODE, false).unwrap();
            b.words.iter().filter(|&&w| w & !(31 << 5) == a64::ubfx(30, 0, bits, 64 - bits)).count()
        };
        // A block begins with RSP within the memory, and what proves RSP by its own
        // access leaves it so: nothing is checked.
        assert_eq!(checks(&[0x50, 0x59, 0x0f, 0x05]), 0); // push rax; pop rcx
        assert_eq!(checks(&[0x48, 0x8b, 0x44, 0x24, 0x08, 0x0f, 0x05]), 0); // mov rax, [rsp + 8]
        assert_eq!(checks(&[0x48, 0x83, 0xec, 0x08, 0x50, 0x0f, 0x05]), 0); // sub rsp, 8; push rax
        assert_eq!(checks(&[0x48, 0x83, 0xc4, 0x08, 0xc3]), 0); // add rsp, 8; ret
        assert_eq!(checks(&[0x48, 0x83, 0xec, 0x08, 0xe8, 0, 0, 0, 0]), 0); // sub rsp, 8; call
        assert_eq!(checks(&[0x48, 0x89, 0xec, 0xc9, 0xeb, 0x00]), 1); // mov rsp, rbp; leave (RBP's own); jmp
        // Moved and not proved: checked once, before the block can go on to another.
        assert_eq!(checks(&[0x48, 0x83, 0xec, 0x08, 0x0f, 0x05]), 1); // sub rsp, 8, and the end
        assert_eq!(checks(&[0x48, 0x83, 0xec, 0x08, 0xeb, 0x00]), 1); // sub rsp, 8; jmp
        assert_eq!(checks(&[0x48, 0x83, 0xec, 0x08, 0x48, 0x39, 0xd8, 0x74, 0x00, 0x0f, 0x05]), 1); // ...; cmp rax, rbx; je
        assert_eq!(checks(&[0x48, 0x83, 0xec, 0x08, 0xff, 0xe0]), 1); // sub rsp, 8; jmp rax
        // Written with anything: RET's own check of where it loads, and no other.
        assert_eq!(checks(&[0x48, 0x89, 0xc4, 0xc3]), 1); // mov rsp, rax; ret
        // (POP into RSP is the interpreter's: R214.)
        assert!(translate(&guest(&[0x5c, 0xeb, 0x00], &[]), CODE, false).is_none());

        // As the interpreter has it, joined and not: a frame made and left, with a
        // conditional jump between that asks the host's flags.
        //   push rax; pop rcx; sub rsp, 24; cmp rax, rbx; je +0; mov [rsp + 8], rax;
        //   add rsp, 24; add rsp, 8; jne +0; sub rsp, 8; syscall
        let frame = [
            0x50, 0x59, 0x48, 0x83, 0xec, 0x18, 0x48, 0x39, 0xd8, 0x74, 0x00, 0x48, 0x89, 0x44, 0x24, 0x08, //
            0x48, 0x83, 0xc4, 0x18, 0x48, 0x83, 0xc4, 0x08, 0x75, 0x00, 0x48, 0x83, 0xec, 0x08, 0x0f, 0x05,
        ];
        for (rax, rbx) in [(1, 1), (1, 2)] {
            let (c, _) = checked(&frame, &[], &|c: &mut Cpu| {
                (c.reg[RAX], c.reg[RBX], c.reg[4]) = (rax, rbx, DATA + 2048);
            });
            assert_eq!((c.reg[4], c.steps), (DATA + 2048, 11));
        }

        // RSP given something that is no address: the block is left before its jump,
        // and nothing is run by blocks until RSP is within the memory again.
        //   mov rsp, rax; jmp +0; nop; nop; jmp +0; mov rsp, rbx; jmp +0; nop; syscall
        let code = [0x48, 0x89, 0xc4, 0xeb, 0x00, 0x90, 0x90, 0xeb, 0x00, 0x48, 0x89, 0xdc, 0xeb, 0x00, 0x90, 0x0f, 0x05];
        for exact in [true, false] {
            for rax in [0x8000_0000_0000_0000, u64::MAX, 0] {
                let mut m = guest(&code, &[]);
                // (0 here for the first address past the memory's end.)
                let rax = if rax == 0 { m.size() } else { rax };
                let mut jit = Jit::new(exact, 1).unwrap();
                let c = both(&mut jit, &mut m, CODE, &|c: &mut Cpu| (c.reg[RAX], c.reg[RBX]) = (rax, DATA + 64));
                assert_eq!((c.reg[4], c.steps), (DATA + 64, 9));
                // The first block (left at its jump), and from the third jump on two
                // (the jump's, and what follows it).
                assert_eq!((jit.stats.entered, jit.stats.left_for_interpreter), (3, 1), "rax {rax:#x}");
            }
        }
        // And a block is not begun with RSP outside the memory.
        let mut m = guest(&[0x90, 0x90, 0x0f, 0x05], &[]);
        let size = m.size();
        let mut jit = Jit::new(false, 1).unwrap();
        both(&mut jit, &mut m, CODE, &|c: &mut Cpu| c.reg[4] = size);
        assert_eq!(jit.stats.entered, 0);

        // What is not checked faults in the guard, and is the guest's fault there:
        // a push below the memory, a pop in its last page (never mapped), a return
        // from beyond its end.
        // (Each from the end of its own memory: how much is reserved is what the
        // host gives, which is not the same for every one.)
        let cases: [(&[u8], i64, i64, Access, u64); 3] = [
            (&[0x90, 0x50, 0x0f, 0x05], 0, -8, Access::Write, CODE + 1),
            (&[0x90, 0x58, 0x0f, 0x05], -8, 0, Access::Read, CODE + 1),
            (&[0x48, 0x83, 0xc4, 0x10, 0xc3], -8, 16, Access::Read, CODE + 4),
        ];
        for (code, rsp, moved, access, rip) in cases {
            let mut m = guest(code, &[]);
            // RSP at the memory's beginning, or 8 below its end; the access is at
            // RSP moved by so much, where RSP is found if the instruction moved it.
            let rsp = if rsp < 0 { m.size().wrapping_add_signed(rsp) } else { 0 };
            let at = rsp.wrapping_add_signed(moved);
            let rsp_then = if moved > 0 { at } else { rsp };
            let mut jit = Jit::new(false, 1).unwrap();
            let mut c = Cpu::new(CODE, DATA + 4096);
            c.reg[4] = rsp;
            let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("{code:02x?} went on") };
            assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(at, access)), "{code:02x?}");
            assert_eq!((c.rip, c.reg[4], c.steps, jit.stats.faults), (rip, rsp_then, 1, 1), "{code:02x?}");
        }
    }

    #[test]
    fn rsp_as_the_hosts_address() {
        // R214. RSP's register holds the host's address in blocks: every way RSP is
        // named that is translated, against the interpreter, with the flags of what
        // moves it read after.
        //   push rax; push rsp; pop rcx; mov rbp, rsp; lea rdx, [rsp + 8];
        //   lea rsi, [rsp + rax * 2 + 16]; sub rsp, 0x18; setb r8b; add rsp, -0x80;
        //   setc r9b; sub rsp, 0x1000; add rsp, 0x1000; add rsp, 0x80;
        //   mov [rsp + 8], rsp; mov rdi, [rsp + 8]; cmp rsp, rdi; sete r10b;
        //   cmp rdi, rsp; setne r11b; cmp rsp, [rsp + 8]; sete r12b;
        //   cmp [rsp + 8], rsp; setb r13b; mov qword [rsp + 0x100], 0x1234;
        //   add [rsp + 0x100], rax; movzx ebx, byte [rsp + 0x101];
        //   movsx r14, word [rsp + 0x100]; movsxd r15, dword [rsp + 0x100];
        //   inc qword [rsp + 0x100]; cmp byte [rsp + 0x100], 0x39; sete al;
        //   movdqu [rsp + 0x21], xmm1; movdqu xmm2, [rsp + 0x21];
        //   movaps [rsp + 0x40], xmm1; movaps xmm3, [rsp + 0x40];
        //   movsd xmm4, [rsp + 0x48]; movq [rsp + 0x50], xmm4;
        //   mov r8, [rsp + rax * 8 + 0x20]; and rsp, -16; xchg rsp, rax; xchg rax, rsp;
        //   test rsp, rsp; setz r9b; mov rsp, rbp; lea rsp, [rsp - 16];
        //   lea rsp, [rbp - 8]; mov rsp, [rbp - 8]; call f; leave; syscall;
        //   f: push rbx; push rsp; pop rbx; pop rbx; ret
        let code = [
            0x50, 0x54, 0x59, 0x48, 0x89, 0xe5, 0x48, 0x8d, 0x54, 0x24, 0x08, 0x48, 0x8d, 0x74, 0x44, 0x10, //
            0x48, 0x83, 0xec, 0x18, 0x41, 0x0f, 0x92, 0xc0, 0x48, 0x83, 0xc4, 0x80, 0x41, 0x0f, 0x92, 0xc1, //
            0x48, 0x81, 0xec, 0x00, 0x10, 0x00, 0x00, 0x48, 0x81, 0xc4, 0x00, 0x10, 0x00, 0x00, 0x48, 0x81, //
            0xc4, 0x80, 0x00, 0x00, 0x00, 0x48, 0x89, 0x64, 0x24, 0x08, 0x48, 0x8b, 0x7c, 0x24, 0x08, 0x48, //
            0x39, 0xfc, 0x41, 0x0f, 0x94, 0xc2, 0x48, 0x39, 0xe7, 0x41, 0x0f, 0x95, 0xc3, 0x48, 0x3b, 0x64, //
            0x24, 0x08, 0x41, 0x0f, 0x94, 0xc4, 0x48, 0x39, 0x64, 0x24, 0x08, 0x41, 0x0f, 0x92, 0xc5, 0x48, //
            0xc7, 0x84, 0x24, 0x00, 0x01, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x48, 0x01, 0x84, 0x24, 0x00, //
            0x01, 0x00, 0x00, 0x0f, 0xb6, 0x9c, 0x24, 0x01, 0x01, 0x00, 0x00, 0x4c, 0x0f, 0xbf, 0xb4, 0x24, //
            0x00, 0x01, 0x00, 0x00, 0x4c, 0x63, 0xbc, 0x24, 0x00, 0x01, 0x00, 0x00, 0x48, 0xff, 0x84, 0x24, //
            0x00, 0x01, 0x00, 0x00, 0x80, 0xbc, 0x24, 0x00, 0x01, 0x00, 0x00, 0x39, 0x0f, 0x94, 0xc0, 0xf3, //
            0x0f, 0x7f, 0x4c, 0x24, 0x21, 0xf3, 0x0f, 0x6f, 0x54, 0x24, 0x21, 0x0f, 0x29, 0x4c, 0x24, 0x40, //
            0x0f, 0x28, 0x5c, 0x24, 0x40, 0xf2, 0x0f, 0x10, 0x64, 0x24, 0x48, 0x66, 0x0f, 0xd6, 0x64, 0x24, //
            0x50, 0x4c, 0x8b, 0x44, 0xc4, 0x20, 0x48, 0x83, 0xe4, 0xf0, 0x48, 0x94, 0x48, 0x94, 0x48, 0x85, //
            0xe4, 0x41, 0x0f, 0x94, 0xc1, 0x48, 0x89, 0xec, 0x48, 0x8d, 0x64, 0x24, 0xf0, 0x48, 0x8d, 0x65, //
            0xf8, 0x48, 0x8b, 0x65, 0xf8, 0xe8, 0x03, 0x00, 0x00, 0x00, 0xc9, 0x0f, 0x05, 0x53, 0x54, 0x5b, //
            0x5b, 0xc3,
        ];
        for rax in [4, 5] {
            let (c, m) = checked(&code, &[], &|c: &mut Cpu| {
                (c.reg[RAX], c.reg[RBX], c.reg[4]) = (rax, 0x1111, DATA + 2048);
                (c.xmm[2], c.xmm[3]) = (0x0102_0304_0506_0708, 0xf1e2_d3c4_b5a6_9788);
            });
            // RSP as it began, and RBP what was pushed first.
            assert_eq!((c.reg[4], c.reg[5]), (DATA + 2048, rax));
            assert_eq!(m.read_u64(DATA + 2048 - 32 + 0x100).unwrap(), 0x1235 + rax);
        }

        // In a guest of two threads, where loads and stores are ordered.
        for exact in [true, false] {
            let mut m = guest(&code, &[]);
            let mut jit = Jit::new(exact, 1).unwrap();
            jit.ordered = true;
            let c = both(&mut jit, &mut m, CODE, &|c: &mut Cpu| (c.reg[RAX], c.reg[4]) = (4, DATA + 2048));
            assert_eq!((c.reg[4], c.reg[5]), (DATA + 2048, 4));
            assert!(jit.stats.entered >= 1);
        }
    }

    #[test]
    fn pushes_and_pops_in_pairs() {
        // R215. Two PUSHes in a row are one store of a pair, two POPs into two
        // registers one load, and so is a POP and the RET after it.
        //   push rax; push rbx; push rcx; pop rdx; pop rsi; pop rdi; push rax; push rax;
        //   pop rbx; pop rbx; call f; syscall; f: push rbp; pop rbp; ret
        let code = [0x50, 0x53, 0x51, 0x5a, 0x5e, 0x5f, 0x50, 0x50, 0x5b, 0x5b, 0xe8, 0x02, 0, 0, 0, 0x0f, 0x05, 0x55, 0x5d, 0xc3];
        let m = guest(&code, &[]);
        let pairs = |at: u64| {
            let b = translate(&m, at, false).unwrap();
            let count = |form: u32| b.words.iter().filter(|&&w| w & 0xffff_8000 == form).count();
            (b.starts.len(), count(0xa9bf_0000), count(0xa8c1_0000))
        };
        // (Not a POP of one register twice.)
        assert_eq!(pairs(CODE), (11, 2, 1));
        assert_eq!(pairs(CODE + 17), (3, 0, 1));
        let (c, _) = checked(&code, &[], &|c: &mut Cpu| {
            (c.reg[RAX], c.reg[RBX], c.reg[cpu::RCX], c.reg[4], c.reg[5]) = (0x1111, 0x2222, 0x3333, DATA + 2048, 0x5555);
        });
        assert_eq!((c.reg[2], c.reg[6], c.reg[7], c.reg[RBX], c.reg[4], c.reg[5], c.steps), (0x3333, 0x2222, 0x1111, 0x1111, DATA + 2048, 0x5555, 15));

        // A pair that faults is the two done again one by one: where the first can
        // be made and the second not, the first is made and the fault is the
        // second's; where neither can, it is the first's.
        //   nop; push rax; push rbx; syscall / nop; pop rax; pop rbx; syscall /
        //   nop; pop rax; ret
        // (The data's page and three more: a whole page of any host's.)
        const END: u64 = DATA + 16384;
        let cases: [(&[u8], u64, u64, Access, u64, u64, u64); 5] = [
            (&[0x90, 0x50, 0x53, 0x0f, 0x05], DATA + 8, DATA - 8, Access::Write, CODE + 2, DATA, 2),
            (&[0x90, 0x50, 0x53, 0x0f, 0x05], DATA, DATA - 8, Access::Write, CODE + 1, DATA, 1),
            (&[0x90, 0x58, 0x5b, 0x0f, 0x05], END - 8, END, Access::Read, CODE + 2, END, 2),
            (&[0x90, 0x58, 0x5b, 0x0f, 0x05], END, END, Access::Read, CODE + 1, END, 1),
            (&[0x90, 0x58, 0xc3], END - 8, END, Access::Read, CODE + 2, END, 2),
        ];
        for (code, rsp, at, access, rip, rsp_then, steps) in cases {
            let mut m = guest(code, &[0x77; 4096]);
            m.map(DATA + 4096, 12288, R | W).unwrap();
            let mut jit = Jit::new(false, 1).unwrap();
            let mut c = Cpu::new(CODE, DATA + 4096);
            (c.reg[4], c.reg[RAX], c.reg[RBX]) = (rsp, 0x1111, 0x2222);
            let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("{code:02x?} went on") };
            assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(at, access)), "{code:02x?}");
            assert_eq!((c.rip, c.reg[4], c.steps, c.reg[RBX]), (rip, rsp_then, steps, 0x2222), "{code:02x?} from {rsp:#x}");
            assert!(jit.stats.faults >= 1, "{code:02x?}");
            // The first PUSH made, where it could be.
            if access == Access::Write && steps == 2 {
                assert_eq!(m.read_u64(DATA).unwrap(), 0x1111);
            }
        }
    }

    #[test]
    fn add_rsp_before_a_return() {
        // R216. An ADD or a SUB of RSP and a constant with POPs and a RET after it
        // writes the record of the flags and not the host's flags; what reads the
        // flags after the return reads the record.
        //   call f; setb al; call g; setnb bl; syscall
        //   f: pop rcx; push rcx; push rcx; sub rsp, -8; ret
        //   g: push rbx; sub rsp, 8; add rsp, 8; pop rbx; ret
        let code = [
            0xe8, 13, 0, 0, 0, 0x0f, 0x92, 0xc0, 0xe8, 13, 0, 0, 0, 0x0f, 0x93, 0xc3, 0x0f, 0x05, //
            0x59, 0x51, 0x51, 0x48, 0x83, 0xec, 0xf8, 0xc3, //
            0x53, 0x48, 0x83, 0xec, 0x08, 0x48, 0x83, 0xc4, 0x08, 0x5b, 0xc3,
        ];
        let m = guest(&code, &[]);
        // Neither block makes the host's flags of RSP and the constant
        // (`adds xzr, x25, x26` or `subs xzr, x25, x26`).
        for at in [CODE + 18, CODE + 26] {
            let b = translate(&m, at, false).unwrap();
            assert_eq!(b.starts.len(), 5);
            assert!(!b.words.iter().any(|&w| w & 0xbfff_ffff == 0xab1a_033f), "{at:#x}: {:08x?}", b.words);
        }
        let (c, _) = checked(&code, &[], &|c: &mut Cpu| {
            (c.reg[RAX], c.reg[RBX], c.reg[4]) = (0, 0x7700, DATA + 2048);
        });
        assert_eq!((c.reg[RAX], c.reg[RBX], c.reg[4], c.steps), (1, 0x7701, DATA + 2048, 15));
    }

    #[test]
    fn without_the_checks_of_addresses() {
        // ADR 0024, R220. Without `--strict-memory` no address is looked at before
        // it is used. What is left: an address a little outside the guest's memory
        // is in the 4 MB where nothing is mapped, the host refuses it, and the
        // instruction is the interpreter's as it is with the checks.
        //   mov rax, [rbx+8]; mov [rbx+16], rax; push rax; pop rcx; syscall
        let code = [0x48, 0x8b, 0x43, 0x08, 0x48, 0x89, 0x43, 0x10, 0x50, 0x59, 0x0f, 0x05];
        let m = guest(&code, &[0x11; 4096]);
        let strict = translate(&m, CODE, false).unwrap();
        let loose = with_loose(|| translate(&m, CODE, false).unwrap());
        // (A check is two words, and the first access to an address has one.)
        assert!(loose.words.len() + 2 <= strict.words.len(), "{} and {}", loose.words.len(), strict.words.len());
        assert_eq!(loose.starts.len(), strict.starts.len());
        // In the memory both do the same.
        let run = |rbx: u64, rsp: u64, loose: bool| {
            let go = || {
                let mut m = guest(&code, &[0x11; 4096]);
                let mut jit = Jit::new(false, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                (c.reg[RBX], c.reg[4]) = (rbx, rsp);
                let stop = match jit.run(&mut c, &mut m) {
                    Event::Stop(stop) => Some(stop),
                    _ => None,
                };
                (stop, c.rip, c.reg[RAX], c.reg[cpu::RCX], c.reg[4], c.steps, jit.stats.faults)
            };
            if loose { with_loose(go) } else { go() }
        };
        let (inside, outside) = (run(DATA, DATA + 2048, true), run(DATA, DATA + 2048, false));
        assert_eq!(inside, outside);
        assert_eq!((inside.0, inside.2, inside.5), (None, 0x1111_1111_1111_1111, 5));
        // A little below nothing, a little past the end, and RSP likewise: the
        // same stop at the same instruction, by the host's fault and not a check.
        let end = m.size();
        for (rbx, rsp) in [(0u64.wrapping_sub(16), DATA + 2048), (0u64.wrapping_sub(1 << 20), DATA + 2048), (end - 8, DATA + 2048), (end + 4096, DATA + 2048), (DATA, 0u64.wrapping_sub(64)), (DATA, end + 64)] {
            let (with, without) = (run(rbx, rsp, false), run(rbx, rsp, true));
            assert!(with.0.is_some(), "{rbx:#x} {rsp:#x}: went on with the checks");
            assert_eq!((with.0, with.1, with.2, with.3, with.4, with.5), (without.0, without.1, without.2, without.3, without.4, without.5), "{rbx:#x} {rsp:#x}");
            // (With RSP outside the memory no block is begun at all: R208.)
            assert!(without.6 >= 1 || rbx == DATA, "{rbx:#x} {rsp:#x}: no fault of the host's");
        }

        // MOVAPS from an address that is not a multiple of sixteen: x86's fault
        // with the checks, and read as MOVUPS would read it without.
        //   movaps xmm0, [rbx]; syscall
        let code = [0x0f, 0x28, 0x03, 0x0f, 0x05];
        let run = |loose: bool| {
            let go = || {
                let mut m = guest(&code, &[0x22; 4096]);
                let mut jit = Jit::new(false, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RBX] = DATA + 8;
                (matches!(jit.run(&mut c, &mut m), Event::Stop(_)), c.steps)
            };
            if loose { with_loose(go) } else { go() }
        };
        assert_eq!(run(false), (true, 0));
        assert_eq!(run(true), (false, 2));
    }

    /// What `f` does on a thread that is without the checks of addresses.
    fn with_loose<T>(f: impl FnOnce() -> T) -> T {
        crate::jit::translate::LOOSE.set(true);
        let got = f();
        crate::jit::translate::LOOSE.set(false);
        got
    }

    #[test]
    fn exchanges_of_two_registers() {
        // R204. XCHG r/m, r of two registers (87h) and XCHG rAX, r (90h to 97h), at 32
        // and 64 bits, every pair: each a program that ends in SYSCALL, one after
        // another in one memory.
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for wide in [false, true] {
            for a in 0..16u8 {
                for b in 0..16u8 {
                    programs.push((CODE + code.len() as u64, 1));
                    let rex = 0x40 | (wide as u8) << 3 | (a >> 3) << 2 | b >> 3;
                    if rex != 0x40 {
                        code.push(rex);
                    }
                    code.extend([0x87, 0xc0 | (a & 7) << 3 | b & 7, 0x0f, 0x05]);
                }
                // With the A register: 90h alone is NOP, and no instruction to count.
                programs.push((CODE + code.len() as u64, 1));
                let rex = 0x40 | (wide as u8) << 3 | a >> 3;
                if rex != 0x40 {
                    code.push(rex);
                }
                code.extend([0x90 | a & 7, 0x0f, 0x05]);
            }
        }
        let mut m = guest(&code, &[]);
        for &(rip, n) in &programs {
            assert_eq!(translate(&m, rip, false).map(|b| b.starts.len()), Some(n), "at {:#x}", rip - CODE);
        }
        let mut jit = Jit::new(true, 1).unwrap();
        for &(rip, _) in &programs {
            both(&mut jit, &mut m, rip, &|c: &mut Cpu| {
                // (RSP as it is, within the memory: a block is begun with no other,
                // R208.)
                for (i, r) in c.reg.iter_mut().enumerate().filter(|&(i, _)| i != 4) {
                    *r = 0x8123_4567_89ab_cdef_u64.rotate_left(4 * i as u32) ^ i as u64;
                }
            });
        }
        // Those that leave RSP outside the memory are left for the interpreter at
        // the block's end, and are held to it by the whole run alone: of 64 bits, 30
        // pairs and one short form. (Of 32 bits, what RSP is given is within it.)
        assert!(jit.stats.checked as usize >= programs.len() - 31);
        assert_eq!(jit.stats.left_for_interpreter, 31);
        // Of 16 bits, and LOCK before two registers (no instruction), are not
        // translated; NOP is, with 66h too.
        for refused in [&[0x66u8, 0x87, 0xd8, 0x0f, 0x05][..], &[0xf0, 0x87, 0xd8, 0x0f, 0x05], &[0x66, 0x91, 0x0f, 0x05], &[0x66, 0x41, 0x90, 0x0f, 0x05]] {
            assert!(translate(&guest(refused, &[]), CODE, false).is_none(), "{refused:02x?}");
        }
        for nop in [&[0x90u8, 0x0f, 0x05][..], &[0x66, 0x90, 0x0f, 0x05]] {
            assert_eq!(translate(&guest(nop, &[]), CODE, false).map(|b| b.starts.len()), Some(1));
        }
    }

    #[test]
    fn shufpd_and_the_inserts_of_a_general_register() {
        // R204. SHUFPD with each of its constants (and bits above the two that
        // count), from a register, from itself and from memory; behind VEX with a
        // first source of its own. PINSRD at each element and PINSRQ at both, from a
        // register and from memory; behind VEX (W clear). Each a program of one
        // instruction and SYSCALL.
        let mut list: Vec<Vec<u8>> = Vec::new();
        for imm in [0u8, 1, 2, 3, 0xfe, 0x55] {
            list.push(vec![0x66, 0x0f, 0xc6, 0xca, imm]); // shufpd xmm1, xmm2
            list.push(vec![0x66, 0x0f, 0xc6, 0xc9, imm]); // shufpd xmm1, xmm1
            list.push(vec![0x66, 0x0f, 0xc6, 0x0e, imm]); // shufpd xmm1, [rsi]
            list.push(vec![0x66, 0x45, 0x0f, 0xc6, 0xd3, imm]); // shufpd xmm10, xmm11
            list.push(vec![0xc5, 0xe9, 0xc6, 0xcb, imm]); // vshufpd xmm1, xmm2, xmm3
            list.push(vec![0xc5, 0xe9, 0xc6, 0x0e, imm]); // vshufpd xmm1, xmm2, [rsi]
        }
        for imm in [0u8, 1, 2, 3, 0xf6] {
            list.push(vec![0x66, 0x0f, 0x3a, 0x22, 0xc8, imm]); // pinsrd xmm1, eax
            list.push(vec![0x66, 0x41, 0x0f, 0x3a, 0x22, 0xc9, imm]); // pinsrd xmm1, r9d
            list.push(vec![0x66, 0x0f, 0x3a, 0x22, 0x4e, 0x04, imm]); // pinsrd xmm1, [rsi+4]
            list.push(vec![0x66, 0x48, 0x0f, 0x3a, 0x22, 0xc8, imm]); // pinsrq xmm1, rax
            list.push(vec![0x66, 0x4c, 0x0f, 0x3a, 0x22, 0x56, 0x08, imm]); // pinsrq xmm10, [rsi+8]
            list.push(vec![0xc4, 0xe3, 0x69, 0x22, 0xc8, imm]); // vpinsrd xmm1, xmm2, eax
            list.push(vec![0xc4, 0xe3, 0x69, 0x22, 0x4e, 0x04, imm]); // vpinsrd xmm1, xmm2, [rsi+4]
        }
        let data: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(37) ^ 0xa5).collect();
        for ins in &list {
            let mut code = ins.clone();
            code.extend([0x0f, 0x05]);
            assert_eq!(translate(&guest(&code, &data), CODE, false).map(|b| b.starts.len()), Some(1), "{ins:02x?}");
            checked(&code, &data, &|c| {
                c.reg[RSI] = DATA;
                c.reg[RAX] = 0x1122_3344_5566_7788;
                c.reg[9] = 0x99aa_bbcc_ddee_ff00;
                for i in 0..16 {
                    c.xmm[2 * i] = 0x0102_0304_0506_0708u64.wrapping_mul(i as u64 + 3);
                    c.xmm[2 * i + 1] = 0xf1e2_d3c4_b5a6_9788u64.wrapping_add(i as u64 * 0x0101_0101_0101_0101);
                }
                c.ymm = [0x1111_2222_3333_4444; 32];
            });
        }
        // VPINSRQ (W set) is the interpreter's.
        assert!(translate(&guest(&[0xc4, 0xe3, 0xe9, 0x22, 0xc8, 1, 0x0f, 0x05], &[]), CODE, false).is_none());
    }

    #[test]
    fn moves_that_widen_and_constants() {
        let set = |c: &mut Cpu| {
            c.reg[RAX] = 0x1111_2222_3333_4444;
            // What is above its low 32 bits is not their sign.
            c.reg[RBX] = 0x1_8000_ff80;
            c.reg[RSI] = DATA;
        };
        let data = [0x80u8, 0xff, 0x00, 0x80, 0x7f, 0x01, 0x02, 0x03, 0xfe, 0xff, 0xff, 0xff];
        let run = |code: &[u8]| {
            let mut whole = code.to_vec();
            whole.extend([0x0f, 0x05]);
            checked(&whole, &data, &set).0.reg[RAX]
        };
        // mov eax, 0x80000000: no sign above; mov rax, -0x80000000: the sign.
        assert_eq!(run(&[0xc7, 0xc0, 0, 0, 0, 0x80]), 0x8000_0000);
        assert_eq!(run(&[0x48, 0xc7, 0xc0, 0, 0, 0, 0x80]), 0xffff_ffff_8000_0000);
        assert_eq!(run(&[0xb8, 0xff, 0xff, 0xff, 0xff]), 0xffff_ffff);
        assert_eq!(run(&[0x48, 0xb8, 1, 2, 3, 4, 5, 6, 7, 0x88]), 0x8807_0605_0403_0201);
        // movsx and movzx from a byte and from 16 bits, of memory and of a register,
        // to 32 bits (nothing above) and to 64.
        assert_eq!(run(&[0x0f, 0xbe, 0x06]), 0xffff_ff80);
        assert_eq!(run(&[0x48, 0x0f, 0xbe, 0x06]), 0xffff_ffff_ffff_ff80);
        assert_eq!(run(&[0x0f, 0xbf, 0x06]), 0xffff_ff80);
        assert_eq!(run(&[0x48, 0x0f, 0xbf, 0x46, 0x02]), 0xffff_ffff_ffff_8000);
        assert_eq!(run(&[0x0f, 0xb6, 0x06]), 0x80);
        assert_eq!(run(&[0x48, 0x0f, 0xb7, 0x06]), 0xff80);
        assert_eq!(run(&[0x0f, 0xbe, 0xc3]), 0xffff_ff80);
        assert_eq!(run(&[0x48, 0x0f, 0xbe, 0xc3]), 0xffff_ffff_ffff_ff80);
        assert_eq!(run(&[0x0f, 0xbf, 0xc3]), 0xffff_ff80);
        assert_eq!(run(&[0x48, 0x0f, 0xbf, 0xc3]), 0xffff_ffff_ffff_ff80);
        assert_eq!(run(&[0x0f, 0xb6, 0xc3]), 0x80);
        assert_eq!(run(&[0x0f, 0xb7, 0xc3]), 0xff80);
        // movsxd: the sign of 32 bits to 64, from a register and from memory; without
        // REX.W it is a move of 32 bits.
        assert_eq!(run(&[0x48, 0x63, 0xc3]), 0xffff_ffff_8000_ff80);
        assert_eq!(run(&[0x48, 0x63, 0x46, 0x08]), 0xffff_ffff_ffff_fffe);
        assert_eq!(run(&[0x48, 0x63, 0x46, 0x04]), 0x0302_017f);
        assert_eq!(run(&[0x63, 0xc3]), 0x8000_ff80);
        assert_eq!(run(&[0x63, 0x46, 0x08]), 0xffff_fffe);
        // lea: 64 bits, and 32 with nothing above; mov of 32 bits likewise.
        assert_eq!(run(&[0x48, 0x8d, 0x44, 0x5b, 0x10]), 0x1_8000_ff80u64 * 3 + 0x10);
        assert_eq!(run(&[0x8d, 0x44, 0x5b, 0x10]), 0x8002_fe90);
        assert_eq!(run(&[0x8d, 0x04, 0x9d, 0xf0, 0xff, 0xff, 0xff]), 0x0003_fdf0);
        assert_eq!(run(&[0x89, 0xd8]), 0x8000_ff80);
        assert_eq!(run(&[0x8b, 0x06]), 0x8000_ff80);
    }

    #[test]
    fn arithmetic_on_memory_and_with_constants() {
        let set = |c: &mut Cpu| {
            c.reg[RAX] = 0x1_0000_0005;
            c.reg[RBX] = 0xffff_ffff_ffff_fffb;
            c.reg[RSI] = DATA;
        };
        let data = [0xfbu8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f, 5, 0, 0, 0, 1, 0, 0, 0];
        // Each: the instruction, a jump on a condition of its flags that picks RDX,
        // and the end. The check compares the flags; this compares where it went.
        let run = |ins: &[u8], cc: u8| {
            let mut whole = ins.to_vec();
            whole.extend([0x70 | cc, 7, 0xba, 1, 0, 0, 0, 0xeb, 5, 0xba, 2, 0, 0, 0, 0x0f, 0x05]);
            let (c, m) = checked(&whole, &data, &set);
            (c.reg[RAX], c.reg[RDX] == 2, m.read_u64(DATA).unwrap(), m.read_u64(DATA + 8).unwrap())
        };
        // add [rsi], eax: 32 bits of memory, carry out; add [rsi], rax: 64, overflow.
        assert_eq!(run(&[0x01, 0x06], 2), (0x1_0000_0005, true, 0x7fff_ffff_0000_0000, 0x1_0000_0005));
        assert_eq!(run(&[0x48, 0x01, 0x06], 0), (0x1_0000_0005, true, 0x8000_0001_0000_0000, 0x1_0000_0005));
        // The rest are held to the interpreter alone (`checked` compares registers,
        // flags and memory), under every condition, so that each flag is asked both
        // ways: sub rax, [rsi + 8]; cmp [rsi + 8], rax; cmp [rsi + 12], eax; test; and;
        // or; xor; then with constants of 8 bits with their sign and of 32, to a
        // register and to memory.
        let more: &[&[u8]] = &[
            &[0x48, 0x2b, 0x46, 0x08],
            &[0x48, 0x39, 0x46, 0x08],
            &[0x39, 0x46, 0x0c],
            &[0x85, 0x46, 0x0c],
            &[0x48, 0x21, 0x5e, 0x08],
            &[0x09, 0x1e],
            &[0x48, 0x33, 0x06],
            &[0x48, 0x03, 0x1e],
            &[0x3b, 0x1e],
            &[0x83, 0xc0, 0xfb],
            &[0x48, 0x83, 0xe8, 0x06],
            &[0x48, 0x81, 0xc0, 0, 0, 0, 0x80],
            &[0x81, 0x46, 0x08, 0xfb, 0xff, 0xff, 0x7f],
            &[0x48, 0x83, 0x3e, 0xff],
            &[0x83, 0x0e, 0x04],
            &[0x48, 0x81, 0x26, 0xff, 0xff, 0xff, 0x7f],
            &[0x81, 0x36, 0x04, 0, 0, 0x80],
            &[0x48, 0x83, 0x6e, 0x08, 0x06],
            &[0x48, 0x85, 0x06],
        ];
        for ins in more {
            for cc in 0..16 {
                run(ins, cc);
            }
        }
        // A store of 32 bits leaves the four bytes after it.
        assert_eq!(run(&[0x89, 0x06], 4).2, 0x7fff_ffff_0000_0005);
        // What was certainly written and not: cmp writes nothing, or writes its result.
        assert_eq!(run(&[0x48, 0x39, 0x46, 0x08], 4).2, 0x7fff_ffff_ffff_fffb);
        assert_eq!(run(&[0x83, 0x0e, 0x04], 4).2, 0x7fff_ffff_ffff_ffff);
        // mov [rsi + 8], imm: 32 bits, and 64 from 32 with their sign.
        assert_eq!(run(&[0xc7, 0x46, 0x08, 0, 0, 0, 0x80], 5).3, 0x1_8000_0000);
        assert_eq!(run(&[0x48, 0xc7, 0x46, 0x08, 0, 0, 0, 0x80], 5).3, 0xffff_ffff_8000_0000);
    }

    #[test]
    fn the_stack_calls_and_returns() {
        // call f; mov ebx, eax; syscall;  f: push rsi; push -2; pop rax; pop rdx; ret
        let code = [0xe8, 4, 0, 0, 0, 0x89, 0xc3, 0x0f, 0x05, 0x56, 0x6a, 0xfe, 0x58, 0x5a, 0xc3];
        let (c, m) = checked(&code, &[], &|c| c.reg[RSI] = 0x1234);
        assert_eq!((c.reg[RAX], c.reg[RBX], c.reg[RDX]), (u64::MAX - 1, 0xffff_fffe, 0x1234));
        // RSP is where it began, and what was pushed is under it.
        assert_eq!(c.reg[crate::cpu::RSP], DATA + 4096);
        assert_eq!(m.read_u64(DATA + 4096 - 8), Ok(CODE + 5));
        assert_eq!(m.read_u64(DATA + 4096 - 16), Ok(0x1234));
        assert_eq!(m.read_u64(DATA + 4096 - 24), Ok(u64::MAX - 1));
    }

    #[test]
    fn a_store_to_translated_code_forgets_it_and_is_made() {
        // again: mov eax, 7 (the 7 is what gets written over); inc of a counter in
        // memory by add; mov byte-wise is not translated, so the store is the
        // interpreter's: mov dword [rip + again + 1 - next], 9; cmp dword [rsi], 3;
        // jne again; syscall
        let mut code = vec![0xb8, 7, 0, 0, 0, 0x83, 0x06, 0x01];
        let store_at = code.len();
        code.extend([0xc7, 0x05, 0, 0, 0, 0, 9, 0, 0, 0]);
        let disp = 1i32 - (store_at as i32 + 10);
        code[store_at + 2..store_at + 6].copy_from_slice(&disp.to_le_bytes());
        code.extend([0x83, 0x3e, 0x03, 0x75]);
        code.push((-(code.len() as i32 + 1)) as u8);
        code.extend([0x0f, 0x05]);
        // The code must be writable to the guest for it to write itself. Checked block
        // by block, and joined.
        for check in [true, false] {
            let mut m = Mem::reserve().unwrap();
            m.map(CODE, 4096, R | W | X).unwrap();
            m.write_bytes(CODE, &code).unwrap();
            m.map(DATA, 4096, R | W).unwrap();
            let mut jit = Jit::new(check, 1).unwrap();
            let c = both(&mut jit, &mut m, CODE, &|c| c.reg[RSI] = DATA);
            // Three times round; the second and third with the constant as written.
            assert_eq!(c.reg[RAX], 9);
            assert_eq!(m.read_u32(DATA), Ok(3));
            assert_eq!(m.read_u32(CODE + 1), Ok(9));
            // The store from a block was a fault that left the block; the page's
            // blocks were forgotten each time and made again.
            assert!(jit.stats.faults >= 1 && jit.stats.forgotten >= 1, "faults {}, forgotten {}", jit.stats.faults, jit.stats.forgotten);
            assert!(!m.is_code(DATA));
        }
    }

    #[test]
    fn a_fault_in_a_block_is_the_guests_at_that_instruction() {
        // add eax, 1; add ebx, [rsi]; add eax, 1; syscall, with RSI nowhere.
        let code = [0x83, 0xc0, 0x01, 0x03, 0x1e, 0x83, 0xc0, 0x01, 0x0f, 0x05];
        for exact in [true, false] {
            let mut m = guest(&code, &[]);
            let mut jit = Jit::new(exact, 1).unwrap();
            let mut c = Cpu::new(CODE, DATA + 4096);
            c.reg[RSI] = 0x90_0000;
            c.reg[RAX] = 0x7fff_ffff;
            let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
            assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(0x90_0000, Access::Read)));
            // On the second instruction, the first done and counted.
            assert_eq!((c.rip, c.steps, c.reg[RAX], c.reg[RBX]), (CODE + 3, 1, 0x8000_0000, 0));
            assert_eq!(jit.stats.faults, 1);
            if exact {
                // With every record written, the flags are as the first instruction
                // left them (the sign and the overflow of 7FFFFFFFh and one).
                assert_eq!(c.rflags & 0x8d5, 0x894);
            } else {
                // Without: the first instruction's flags are dead (the second writes
                // them all), so no record was made of them, and what is shown at the
                // fault is what they were before. Nothing can read them (R013); a
                // signal handler, when there is one, would be shown them stale.
                assert_eq!(c.rflags & 0x8d5, 0);
            }
        }
    }

    #[test]
    fn a_loop_of_joined_blocks_stays_in_generated_code() {
        // mov edx, 0; again: add edx, 3; sub ebx, 1; jne again; syscall
        let code = [0xba, 0, 0, 0, 0, 0x83, 0xc2, 0x03, 0x83, 0xeb, 0x01, 0x75, 0xf8, 0x0f, 0x05];
        let rounds = 100_000u64;
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE, &|c| c.reg[RBX] = rounds);
        assert_eq!(c.reg[RDX], 3 * rounds);
        // The count is every instruction's: the first, three a round, and the SYSCALL.
        assert_eq!(c.steps, 1 + 3 * rounds + 1);
        // Generated code was gone into a few times, not once a round: the loop's jump
        // back was joined to the loop's own block.
        assert!(jit.stats.entered < 10, "entered {} times", jit.stats.entered);
        assert!(jit.stats.joined >= 1);
        assert_eq!(jit.stats.in_blocks, 1 + 3 * rounds);
    }

    #[test]
    fn a_fault_after_joined_blocks_counts_what_ran() {
        // again: add edx, 1; sub ebx, 1; jne again; mov eax, [rsi]; syscall, with RSI
        // nowhere: the load is in a block of its own, come to by a joined jump.
        let code = [0x83, 0xc2, 0x01, 0x83, 0xeb, 0x01, 0x75, 0xf8, 0x8b, 0x06, 0x0f, 0x05];
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        // Twice: the second time the loop's block is gone into with the load's block
        // already joined behind it, so the fault is in a block that was not the one
        // gone into.
        for _ in 0..2 {
            let mut c = Cpu::new(CODE, DATA + 4096);
            c.reg[RBX] = 50;
            c.reg[RSI] = 0x90_0000;
            let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
            assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(0x90_0000, Access::Read)));
            // Fifty rounds of three, and RIP on the load, with the flags of the last
            // SUB (zero, parity) settled for whoever looks.
            assert_eq!((c.rip, c.steps, c.reg[RDX]), (CODE + 8, 150, 50));
            assert_eq!(c.rflags & 0x8d5, 0x44);
        }
        assert_eq!(jit.stats.faults, 2);
    }

    #[test]
    fn a_block_is_not_joined_over_what_the_interpreter_runs_between() {
        // again: add edx, 1; add dx, 0x10 (16 bits: the interpreter's); jmp next;
        // next: sub ebx, 1; jne again; syscall. The first block's way out is to the
        // 16-bit instruction, not to the block at `next` that is arrived at after it.
        let code = [0x83, 0xc2, 0x01, 0x66, 0x83, 0xc2, 0x10, 0xeb, 0x00, 0x83, 0xeb, 0x01, 0x75, 0xf2, 0x0f, 0x05];
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE, &|c| c.reg[RBX] = 20);
        assert_eq!(c.reg[RDX], 20 * 0x11);
        assert_eq!(c.steps, 20 * 5 + 1);
    }

    #[test]
    fn a_call_in_a_loop_goes_to_its_function_every_time() {
        // again: call f; sub ebx, 1; jne again; syscall;  f: add edx, 5; ret
        // A return's target is not a constant: the jump the call left by must not be
        // taken for one to wherever the return then goes.
        let code = [0xe8, 0x07, 0, 0, 0, 0x83, 0xeb, 0x01, 0x75, 0xf6, 0x0f, 0x05, 0x83, 0xc2, 0x05, 0xc3];
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE, &|c| c.reg[RBX] = 30);
        assert_eq!(c.reg[RDX], 150);
        assert_eq!(c.reg[crate::cpu::RSP], DATA + 4096);
        assert_eq!(c.steps, 30 * 5 + 1);
        // After the first, a return finds its block in the table: generated code is
        // not left thirty times.
        assert!(jit.stats.entered < 10, "entered {} times", jit.stats.entered);
    }

    #[test]
    fn calls_and_jumps_through_a_register_and_through_memory() {
        //  0 again: call rax         (f)
        //  2        call [rsi]       (g)
        //  4        sub ebx, 1
        //  7        je done
        //  9        jmp [rsi + 8]    (again)
        // 12 done:  syscall
        // 14 f:     add edx, 5; ret
        // 18 g:     add edx, 7; ret
        let code = [0xff, 0xd0, 0xff, 0x16, 0x83, 0xeb, 0x01, 0x74, 0x03, 0xff, 0x66, 0x08, 0x0f, 0x05, 0x83, 0xc2, 0x05, 0xc3, 0x83, 0xc2, 0x07, 0xc3];
        let mut data = (CODE + 18).to_le_bytes().to_vec();
        data.extend(CODE.to_le_bytes());
        let set = |c: &mut Cpu| {
            c.reg[RAX] = CODE + 14;
            c.reg[RBX] = 40;
            c.reg[RSI] = DATA;
        };
        let (c, _) = checked(&code, &data, &set);
        assert_eq!(c.reg[RDX], 40 * 12);
        assert_eq!(c.reg[crate::cpu::RSP], DATA + 4096);
        // And joined, counted: not once a round out to Rust.
        let mut m = guest(&code, &data);
        let mut jit = Jit::new(false, 1).unwrap();
        both(&mut jit, &mut m, CODE, &set);
        assert!(jit.stats.entered < 20, "entered {} times", jit.stats.entered);
        // call [rsp + 8]: where to is read before the return address is pushed.
        //  0 call [rsp + 8]; 4 syscall; 6 f: add edx, 5; ret
        let code = [0xff, 0x54, 0x24, 0x08, 0x0f, 0x05, 0x83, 0xc2, 0x05, 0xc3];
        let mut data = vec![0u8; 0x810];
        data[0x808..].copy_from_slice(&(CODE + 6).to_le_bytes());
        let (c, m) = checked(&code, &data, &|c| c.reg[crate::cpu::RSP] = DATA + 0x800);
        assert_eq!((c.reg[RDX], c.reg[crate::cpu::RSP]), (5, DATA + 0x800));
        assert_eq!(m.read_u64(DATA + 0x7f8), Ok(CODE + 4));
    }

    #[test]
    fn the_table_grows_and_what_was_made_before_finds_its_way() {
        // One function called from 16 places 2^12 apart, round after round: their
        // return addresses all choose one place of the first table, and four of a
        // table four times larger, and put each other out at every return. The table
        // grows twice, to where each has a place; the blocks made before still find
        // the landings, which they could only do by lookups told the new size. The
        // sum is the same as the interpreter's.
        //   at k * 1000h (k < 16): call f; jmp (k + 1) * 1000h  (the last: sub ebx, 1;
        //   jne 0; syscall)       f at 10000h + 100h: add edx, 3; ret
        const STEP: u64 = 1 << TABLE_BITS;
        const N: u64 = 16;
        let f = CODE + N * STEP + 0x100;
        let mut code = vec![0u8; (N * STEP + 0x110) as usize];
        let rel = |from_end: u64, to: u64| ((to as i64 - from_end as i64) as i32).to_le_bytes();
        for k in 0..N {
            let at = CODE + k * STEP;
            let i = (k * STEP) as usize;
            code[i] = 0xe8;
            code[i + 1..i + 5].copy_from_slice(&rel(at + 5, f));
            if k + 1 < N {
                code[i + 5] = 0xe9;
                code[i + 6..i + 10].copy_from_slice(&rel(at + 10, at + STEP));
            } else {
                code[i + 5..i + 10].copy_from_slice(&[0x83, 0xeb, 0x01, 0x0f, 0x85]);
                code[i + 10..i + 14].copy_from_slice(&rel(at + 14, CODE));
                code[i + 14..i + 16].copy_from_slice(&[0x0f, 0x05]);
            }
        }
        let fi = (f - CODE) as usize;
        code[fi..fi + 4].copy_from_slice(&[0x83, 0xc2, 0x03, 0xc3]);
        let set = |c: &mut Cpu| {
            c.reg[RBX] = 6000;
            c.reg[RDX] = 0;
        };
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE, &set);
        assert_eq!(c.reg[RDX], 6000 * N * 3);
        assert!(jit.stats.grown >= 1, "the table did not grow: {} put out", jit.stats.missed_taken);
        // Grown until the return addresses have a place each: about 21,000 returns
        // missed on the way, and none after. (A lookup still taking the first
        // table's bits would miss at every one of the 96,000.)
        assert_eq!(jit.table.len(), 1 << (TABLE_BITS + 4));
        assert!(jit.stats.left_missed < 30_000, "{} returns not found in the table", jit.stats.left_missed);
    }

    #[test]
    fn two_returns_that_share_a_place_in_the_table_both_arrive() {
        // Two calls of one function from addresses 4000h apart: their return
        // addresses choose the same place, and put each other out of it every time.
        //  near:  call f; jmp far            f at near + 100h: add edx, 3; ret
        //  far:   call f; sub ebx, 1; jne near; syscall
        const FAR: u64 = CODE + (1 << TABLE_BITS);
        let mut code = vec![0u8; (1 << TABLE_BITS) + 32];
        let rel = |from_end: u64, to: u64| ((to as i64 - from_end as i64) as i32).to_le_bytes();
        code[0] = 0xe8;
        code[1..5].copy_from_slice(&rel(CODE + 5, CODE + 0x100));
        code[5] = 0xe9;
        code[6..10].copy_from_slice(&rel(CODE + 10, FAR));
        code[0x100..0x104].copy_from_slice(&[0x83, 0xc2, 0x03, 0xc3]);
        let far = (FAR - CODE) as usize;
        code[far] = 0xe8;
        code[far + 1..far + 5].copy_from_slice(&rel(FAR + 5, CODE + 0x100));
        code[far + 5..far + 8].copy_from_slice(&[0x83, 0xeb, 0x01]);
        code[far + 8] = 0x0f;
        code[far + 9] = 0x85;
        code[far + 10..far + 14].copy_from_slice(&rel(FAR + 14, CODE));
        code[far + 14..far + 16].copy_from_slice(&[0x0f, 0x05]);
        assert_eq!(Jit::place(1 << TABLE_BITS, CODE + 5), Jit::place(1 << TABLE_BITS, FAR + 5));
        let (c, _) = checked(&code, &[], &|c| c.reg[RBX] = 25);
        assert_eq!(c.reg[RDX], 25 * 6);
    }

    #[test]
    fn a_block_that_is_forgotten_is_not_found_in_the_table() {
        // On one page:   again: call r8         (the other page's function)
        //                       mov dword [far + 1], 9
        //                       add edx, eax; sub ebx, 1; jne again; syscall
        // On another:    far:   mov eax, 7; ret
        // The call is through a register: its block is found in the table, and must
        // not be found there once the page it was translated from is written. (The
        // function is not at its page's start: it must not choose the place in the
        // table that `again` chooses, which would put it out by chance.)
        const FAR: u64 = CODE + 0x1_0040;
        let mut near = vec![0x41, 0xff, 0xd0, 0xc7, 0x05, 0, 0, 0, 0, 9, 0, 0, 0, 0x01, 0xc2, 0x83, 0xeb, 0x01, 0x75, 0xec, 0x0f, 0x05];
        near[5..9].copy_from_slice(&((FAR + 1 - (CODE + 13)) as i32).to_le_bytes());
        let far = [0xb8, 7, 0, 0, 0, 0xc3];
        assert_ne!(Jit::place(1 << TABLE_BITS, FAR), Jit::place(1 << TABLE_BITS, CODE));
        for check in [true, false] {
            let mut m = Mem::reserve().unwrap();
            m.map(CODE, 4096, R | W | X).unwrap();
            m.write_bytes(CODE, &near).unwrap();
            m.map(FAR & !0xfff, 4096, R | W | X).unwrap();
            m.write_bytes(FAR, &far).unwrap();
            m.map(DATA, 4096, R | W).unwrap();
            let mut jit = Jit::new(check, 1).unwrap();
            let c = both(&mut jit, &mut m, CODE, &|c| {
                c.reg[RBX] = 4;
                c.reg[8] = FAR;
            });
            assert_eq!(c.reg[RDX], 7 + 3 * 9);
        }
    }

    #[test]
    fn a_jump_joined_to_a_block_that_is_forgotten_is_not_taken_again() {
        // On one page:   again: jmp far
        //                back:  mov dword [far + 1], 9   (writes the other page's code)
        //                       add edx, eax; sub ebx, 1; jne again; syscall
        // On another:    far:   mov eax, 7; jmp back
        // The block at `again` stays (its page is not written); the jump in it was
        // joined to the block at `far`, which is forgotten when its page is written.
        const FAR: u64 = CODE + 0x1_0000;
        let mut near = vec![0xe9, 0, 0, 0, 0, 0xc7, 0x05, 0, 0, 0, 0, 9, 0, 0, 0, 0x01, 0xc2, 0x83, 0xeb, 0x01, 0x75, 0xea, 0x0f, 0x05];
        near[1..5].copy_from_slice(&((FAR - (CODE + 5)) as i32).to_le_bytes());
        near[7..11].copy_from_slice(&((FAR + 1 - (CODE + 15)) as i32).to_le_bytes());
        let mut far = vec![0xb8, 7, 0, 0, 0, 0xe9, 0, 0, 0, 0];
        far[6..10].copy_from_slice(&((CODE as i64 + 5 - (FAR as i64 + 10)) as i32).to_le_bytes());
        for check in [true, false] {
            let mut m = Mem::reserve().unwrap();
            m.map(CODE, 4096, R | W | X).unwrap();
            m.write_bytes(CODE, &near).unwrap();
            m.map(FAR, 4096, R | W | X).unwrap();
            m.write_bytes(FAR, &far).unwrap();
            m.map(DATA, 4096, R | W).unwrap();
            let mut jit = Jit::new(check, 1).unwrap();
            let c = both(&mut jit, &mut m, CODE, &|c| c.reg[RBX] = 4);
            // Seven the first time round, nine the three after.
            assert_eq!(c.reg[RDX], 7 + 3 * 9);
            assert!(jit.stats.forgotten >= 1);
        }
    }

    #[test]
    fn a_store_refused_while_another_thread_had_the_page_closed_is_made() {
        // again: mov [rsi], ebx; sub ebx, 1; jne again; syscall. Its data is far
        // from its code. Another thread marks the data's page as holding code and
        // takes the mark off, over and over, as a thread does that stores beside
        // code of its own: the store is refused now and then, and when this thread
        // asks, the mark is sometimes there and sometimes gone again. Either way
        // the fault is not the guest's (R057).
        let code = [0x89, 0x1e, 0x83, 0xeb, 0x01, 0x75, 0xf9, 0x0f, 0x05];
        let far = CODE + 0x10_0000;
        let mut m = Mem::reserve().unwrap();
        m.map(CODE, 4096, R | W | X).unwrap();
        m.write_bytes(CODE, &code).unwrap();
        m.map(far, 4096, R | W).unwrap();
        m.map(DATA, 4096, R | W).unwrap();
        let mut other = m.view();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    other.mark_code(far, far + 1, true).unwrap();
                    other.mark_code(far, far + 1, false).unwrap();
                }
            });
            let mut jit = Jit::new(false, 1).unwrap();
            let mut c = Cpu::new(CODE, DATA + 4096);
            c.reg[RBX] = 300_000;
            c.reg[RSI] = far;
            let event = jit.run(&mut c, &mut m);
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(matches!(event, Event::Syscall), "the guest was handed {:?}", match event { Event::Stop(stop) => format!("{stop:?}"), _ => "something else".to_string() });
            assert_eq!(c.reg[RBX], 0);
        });
    }

    #[test]
    fn a_store_to_data_beside_code_keeps_the_code() {
        // The code and, two of the guest's pages on, its data: one host page where
        // the host's pages are 16 KB, two where they are 4 KB.
        // again: add [rsi], ebx (the store); add edx, [rsi]; sub ebx, 1; jne again;
        // syscall
        let code = [0x01, 0x1e, 0x03, 0x16, 0x83, 0xeb, 0x01, 0x75, 0xf7, 0x0f, 0x05];
        let rounds = 300u64;
        for check in [true, false] {
            let mut m = Mem::reserve().unwrap();
            m.map(CODE, 4096, R | W | X).unwrap();
            m.write_bytes(CODE, &code).unwrap();
            m.map(CODE + 0x2000, 4096, R | W).unwrap();
            m.map(DATA, 4096, R | W).unwrap();
            let mut jit = Jit::new(check, 1).unwrap();
            let c = both(&mut jit, &mut m, CODE, &|c| {
                c.reg[RBX] = rounds;
                c.reg[RSI] = CODE + 0x2000;
            });
            // The sum of the sums of 300 down to each round's count.
            let total: u64 = (1..=rounds).map(|k| (k..=rounds).sum::<u64>()).sum();
            assert_eq!(c.reg[RDX], total & 0xffff_ffff);
            assert_eq!(m.read_u32(CODE + 0x2000), Ok((rounds * (rounds + 1) / 2) as u32));
            // Nothing was forgotten for it, however often it was written, and the
            // loop's other instructions went on running in their block.
            assert_eq!(jit.stats.forgotten, 0);
            if m.host_page() > 4096 {
                // Where the host cannot tell the two pages apart, every store was
                // made beside the code.
                assert_eq!(jit.stats.beside, rounds);
            } else {
                assert_eq!((jit.stats.beside, jit.stats.faults), (0, 0));
            }
            assert!(m.is_code(CODE));
        }
    }

    #[test]
    fn a_store_that_runs_from_data_into_code_forgets_the_code() {
        // The code begins at a page's start, and a store of eight bytes begins four
        // bytes before it: its upper half lands on the code's first four bytes.
        // again: mov [rsi], rcx; sub ebx, 1; jne again; syscall, at CODE + 4096, with
        // RSI just under it.
        let code = [0x48, 0x89, 0x0e, 0x83, 0xeb, 0x01, 0x75, 0xf8, 0x0f, 0x05];
        let mut m = Mem::reserve().unwrap();
        m.map(CODE, 8192, R | W | X).unwrap();
        // The four bytes of the store that land on the code are what is there
        // already: the program goes on unchanged.
        m.write_bytes(CODE + 4096, &code).unwrap();
        let low = u32::from_le_bytes([code[0], code[1], code[2], code[3]]) as u64;
        m.map(DATA, 4096, R | W).unwrap();
        let mut jit = Jit::new(false, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE + 4096, &|c| {
            c.reg[RBX] = 3;
            c.reg[RSI] = CODE + 4096 - 4;
            c.reg[crate::cpu::RCX] = low << 32 | 0xdddd_dddd;
        });
        assert_eq!(c.reg[RBX], 0);
        assert_eq!(m.read_u32(CODE + 4096 - 4), Ok(0xdddd_dddd));
        // Each round the store reached the code's own page: forgotten each time.
        // (Ordered, the host refuses the first store for its alignment before it
        // looks at the page: the block is dropped for that, R271, and the
        // interpreter's store then finds no block in the page to forget.)
        let ordered = std::env::var_os("R64M_ORDERED").is_some();
        assert_eq!((jit.stats.forgotten, jit.stats.beside), if ordered { (2, 1) } else { (3, 0) });
    }

    #[test]
    fn an_instruction_run_again_after_its_store_faulted_begins_as_it_began() {
        // Each stores to data that lies beside the code (one host page where pages
        // are 16 KB) or to the code's own page, so that the store faults the first
        // time and the instruction is run again: adc [rsi], ebx with the carry set
        // (its own carry out must not be its carry in); xadd [rsi], ebx (the register
        // it changes is one of its operands); sbb; cmpxchg; pop [rsi] (RSP).
        let programs: &[&[u8]] = &[
            &[0xf9, 0x11, 0x1e, 0x0f, 0x05],
            &[0x0f, 0xc1, 0x1e, 0x0f, 0x05],
            &[0xf9, 0x19, 0x1e, 0x0f, 0x05],
            &[0x0f, 0xb1, 0x1e, 0x0f, 0x05],
            &[0x6a, 0x77, 0x8f, 0x06, 0x0f, 0x05],
            &[0xf9, 0xd1, 0x16, 0x0f, 0x05],
        ];
        for (i, code) in programs.iter().enumerate() {
            for data_at in [CODE + 0x2000, CODE + 0x800] {
                let mut m = Mem::reserve().unwrap();
                m.map(CODE, 0x3000, R | W | X).unwrap();
                m.write_bytes(CODE, code).unwrap();
                m.write_u32(data_at, 0xffff_fff0).unwrap();
                m.map(DATA, 4096, R | W).unwrap();
                // A block on the code's page first, so that the page is marked: the
                // program is arrived at once before it is run for the comparison.
                let mut jit = Jit::new(false, 1).unwrap();
                let set = |c: &mut Cpu| {
                    c.reg[RSI] = data_at;
                    c.reg[RBX] = 0x1f;
                    c.reg[RAX] = 0xffff_fff0;
                };
                // (A program of the interpreter's instructions only makes no block:
                // one that is translated is put before it.)
                let mut with_block = vec![0x83, 0xc2, 0x01];
                with_block.extend(*code);
                m.write_bytes(CODE, &with_block).unwrap();
                both(&mut jit, &mut m, CODE, &set);
                assert!(jit.stats.blocks >= 1, "program {i}: no block");
                assert!(jit.stats.beside + jit.stats.forgotten >= 1 || m.host_page() == 4096 && data_at != CODE + 0x800, "program {i}: the store did not fault");
            }
        }
    }

    /// How many of the guest's instructions the block at `CODE` holds, and how many
    /// records of the flags its code writes (an instruction that puts the kind of a
    /// record into x21), with every record written (`exact`) or only those needed.
    fn shape(code: &[u8], exact: bool) -> (usize, usize) {
        let m = guest(code, &[]);
        let built = translate(&m, CODE, exact).expect("a block");
        let records = built.words.iter().filter(|&&w| w & 0xffe0_001f == 0xd280_0015).count();
        (built.starts.len(), records)
    }

    /// The end of a small program that shows its flags: a jump on condition `cc` that
    /// picks RDX, and SYSCALL.
    fn pick(cc: u8) -> [u8; 16] {
        [0x70 | cc, 7, 0xba, 1, 0, 0, 0, 0xeb, 5, 0xba, 2, 0, 0, 0, 0x0f, 0x05]
    }

    /// Runs each instruction of `list` under every condition from the registers that
    /// `set` gives, by blocks each checked and by blocks joined, held to the
    /// interpreter (registers, flags, memory, count). `data` begins the page at RSI.
    fn under_every_condition(list: &[&[u8]], data: &[u8], set: &dyn Fn(&mut Cpu)) {
        // All of them one after another in one memory, each at its own address.
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for ins in list {
            for cc in 0..16 {
                programs.push(CODE + code.len() as u64);
                code.extend(*ins);
                code.extend(pick(cc));
            }
        }
        for check in [true, false] {
            let mut m = guest(&code, data);
            let mut jit = Jit::new(check, 1).unwrap();
            for &rip in &programs {
                // The data is written by some: put back for each.
                m.write_bytes(DATA, data).unwrap();
                both(&mut jit, &mut m, rip, set);
            }
            assert!(jit.stats.entered as usize >= programs.len());
        }
    }

    #[test]
    fn operands_of_8_and_16_bits() {
        // op r/m, r and op r, r/m on AL and BL, on AH and BL, on AX and BX, and on
        // memory; with constants; each under every condition, on pairs that make each
        // flag come out both ways at 8 and at 16 bits.
        let mut list: Vec<Vec<u8>> = Vec::new();
        for op in [0x00u8, 0x08, 0x20, 0x28, 0x30, 0x38, 0x84] {
            list.push(vec![op, 0xd8]); // al, bl
            list.push(vec![op, 0xdc]); // ah, bl
            list.push(vec![op, 0xfc]); // ah, bh
            list.push(vec![op, 0x1e]); // [rsi], bl
            list.push(vec![op, 0x7e, 0x01]); // [rsi + 1], bh
            list.push(vec![0x40, op, 0xf8]); // al, dil (REX: no AH)
            list.push(vec![0x66, op | 1, 0xd8]); // ax, bx
            list.push(vec![0x66, op | 1, 0x1e]); // [rsi], bx
            if op != 0x84 {
                list.push(vec![op | 2, 0xc3]); // al, bl the other way
                list.push(vec![op | 2, 0x26]); // ah, [rsi]
                list.push(vec![0x66, op | 3, 0x06]); // ax, [rsi]
            }
        }
        for field in [0u8, 1, 4, 5, 6, 7] {
            list.push(vec![0x80, 0xc0 | field << 3, 0x81]); // al, 81h
            list.push(vec![0x80, 0xc4 | field << 3, 0x7f]); // ah, 7fh
            list.push(vec![0x80, 0x06 | field << 3, 0xff]); // byte [rsi], ffh
            list.push(vec![0x66, 0x81, 0xc0 | field << 3, 0x00, 0x80]); // ax, 8000h
            list.push(vec![0x66, 0x83, 0xc0 | field << 3, 0xff]); // ax, -1
            list.push(vec![0x66, 0x81, 0x06 | field << 3, 0xff, 0x7f]); // word [rsi], 7fffh
        }
        list.push(vec![0xf6, 0xc3, 0x80]); // test bl, 80h
        list.push(vec![0xf6, 0xc7, 0x01]); // test bh, 1
        list.push(vec![0x66, 0xf7, 0xc3, 0x00, 0x80]); // test bx, 8000h
        list.push(vec![0xf6, 0x06, 0x80]); // test byte [rsi], 80h
        let list: Vec<&[u8]> = list.iter().map(|v| v.as_slice()).collect();
        for (a, b) in [(0x1122_3344_5566_0000u64, 0u64), (0x7f7f, 0x0101), (0x8080, 0x8080), (0xffff, 0x0001), (0x00ff, 0xff01), (0x1234, 0x1234), (0xaaaa_aaaa_aaaa_8001, 0x5555_5555_5555_7fff)] {
            under_every_condition(&list, &[0x80, 0x7f, 0xff, 0x01], &|c| {
                c.reg[RAX] = a;
                c.reg[RBX] = b;
                // DIL is not BH, which has its number without REX.
                c.reg[7] = !b ^ 0x35;
                c.reg[RSI] = DATA;
            });
        }
    }

    #[test]
    fn moves_of_8_and_16_bits_leave_the_rest() {
        let set = |c: &mut Cpu| {
            c.reg[RAX] = 0x1111_2222_3333_4455;
            c.reg[RBX] = 0xaaaa_bbbb_cccc_ddee;
            c.reg[RSI] = DATA;
        };
        let data = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let run = |code: &[u8]| {
            let mut whole = code.to_vec();
            whole.extend([0x0f, 0x05]);
            let (c, m) = checked(&whole, &data, &set);
            (c.reg[RAX], m.read_u64(DATA).unwrap())
        };
        let (a, d) = (0x1111_2222_3333_4455u64, 0x0807_0605_0403_0201u64);
        // To a register: only its low byte, its second byte, or its low 16 bits.
        assert_eq!(run(&[0x88, 0xd8]), (a & !0xff | 0xee, d)); // mov al, bl
        assert_eq!(run(&[0x88, 0xfc]), (a & !0xff00 | 0xdd00, d)); // mov ah, bh
        assert_eq!(run(&[0x88, 0xdc]), (a & !0xff00 | 0xee00, d)); // mov ah, bl
        assert_eq!(run(&[0x88, 0xf8]), (a & !0xff | 0xdd, d)); // mov al, bh
        assert_eq!(run(&[0x66, 0x89, 0xd8]), (a & !0xffff | 0xddee, d)); // mov ax, bx
        assert_eq!(run(&[0x8a, 0x46, 0x02]), (a & !0xff | 0x03, d)); // mov al, [rsi + 2]
        assert_eq!(run(&[0x8a, 0x66, 0x02]), (a & !0xff00 | 0x0300, d)); // mov ah, [rsi + 2]
        assert_eq!(run(&[0x66, 0x8b, 0x46, 0x02]), (a & !0xffff | 0x0403, d)); // mov ax, [rsi + 2]
        assert_eq!(run(&[0xc6, 0xc0, 0x99]), (a & !0xff | 0x99, d)); // mov al, 99h
        assert_eq!(run(&[0xc6, 0xc4, 0x99]), (a & !0xff00 | 0x9900, d)); // mov ah, 99h
        assert_eq!(run(&[0x66, 0xc7, 0xc0, 0x34, 0x12]), (a & !0xffff | 0x1234, d)); // mov ax, 1234h
        // To memory: one byte or two, the neighbours left.
        assert_eq!(run(&[0x88, 0x5e, 0x03]), (a, d & !0xff00_0000 | 0xee00_0000)); // mov [rsi + 3], bl
        assert_eq!(run(&[0x88, 0x7e, 0x03]), (a, d & !0xff00_0000 | 0xdd00_0000)); // mov [rsi + 3], bh
        assert_eq!(run(&[0x66, 0x89, 0x5e, 0x03]), (a, d & !0xff_ff00_0000 | 0xdd_ee00_0000)); // mov [rsi + 3], bx
        assert_eq!(run(&[0xc6, 0x46, 0x03, 0x99]), (a, d & !0xff00_0000 | 0x9900_0000)); // mov byte [rsi + 3], 99h
        assert_eq!(run(&[0x66, 0xc7, 0x46, 0x03, 0x34, 0x12]), (a, d & !0xff_ff00_0000 | 0x12_3400_0000));
        // A displacement too large for one instruction, with AH: both need scratch.
        // mov [rsi + 10000h], ah, with RSI that far under the data.
        let (c, m) = checked(&[0x88, 0xa6, 0x00, 0x00, 0x01, 0x00, 0x0f, 0x05], &data, &|c| {
            c.reg[RAX] = a;
            c.reg[RSI] = DATA - 0x1_0000;
        });
        assert_eq!((c.reg[RAX], m.read_u64(DATA).unwrap()), (a, d & !0xff | 0x44));
        // NOT of a byte, of its second byte, of 16 bits, of memory.
        assert_eq!(run(&[0xf6, 0xd0]), (a ^ 0xff, d));
        assert_eq!(run(&[0xf6, 0xd4]), (a ^ 0xff00, d));
        assert_eq!(run(&[0x66, 0xf7, 0xd0]), (a ^ 0xffff, d));
        assert_eq!(run(&[0xf6, 0x56, 0x01]), (a, d ^ 0xff00));
        assert_eq!(run(&[0x66, 0xf7, 0x16]), (a, d ^ 0xffff));
        assert_eq!(run(&[0xf7, 0x16]), (a, d ^ 0xffff_ffff));
        assert_eq!(run(&[0x48, 0xf7, 0x16]), (a, !d));
        assert_eq!(run(&[0xf7, 0xd0]), (!a & 0xffff_ffff, d));
        assert_eq!(run(&[0x48, 0xf7, 0xd0]), (!a, d));
        // CWDE, CDQE; CDQ and CQO (seen in RDX, moved to RAX).
        assert_eq!(run(&[0x98]).0, 0x4455);
        assert_eq!(run(&[0x48, 0x98]).0, 0x3333_4455);
        assert_eq!(run(&[0xb8, 0x00, 0x80, 0x00, 0x00, 0x98]).0, 0xffff_8000);
        assert_eq!(run(&[0xb8, 0x00, 0x00, 0x00, 0x80, 0x48, 0x98]).0, 0xffff_ffff_8000_0000);
        assert_eq!(run(&[0xb8, 0x00, 0x00, 0x00, 0x80, 0x99, 0x89, 0xd0]).0, 0xffff_ffff);
        assert_eq!(run(&[0x99, 0x48, 0x89, 0xd0]).0, 0);
        assert_eq!(run(&[0x48, 0x89, 0xd8, 0x48, 0x99, 0x48, 0x89, 0xd0]).0, u64::MAX);
    }

    #[test]
    fn shifts_and_their_flags() {
        // SHL, SHR, SAR (and SAL, which is SHL) of EAX and of RAX by constants and by
        // one, each under every condition.
        let mut list: Vec<Vec<u8>> = Vec::new();
        for field in [4u8, 5, 6, 7] {
            for n in [0u8, 1, 2, 7, 31, 32, 33, 63, 64, 0xff] {
                list.push(vec![0xc1, 0xc0 | field << 3, n]);
                list.push(vec![0x48, 0xc1, 0xc0 | field << 3, n]);
            }
            list.push(vec![0xd1, 0xc0 | field << 3]);
            list.push(vec![0x48, 0xd1, 0xc0 | field << 3]);
            // By CL: of EAX, of RAX, and of RCX itself.
            list.push(vec![0xd3, 0xc0 | field << 3]);
            list.push(vec![0x48, 0xd3, 0xc0 | field << 3]);
            list.push(vec![0x48, 0xd3, 0xc1 | field << 3]);
            // And with a compare before, whose flags a shift by nothing leaves.
            list.push(vec![0x39, 0xd8, 0xd3, 0xc0 | field << 3]);
            list.push(vec![0x39, 0xd8, 0x48, 0xd3, 0xc0 | field << 3]);
        }
        let list: Vec<&[u8]> = list.iter().map(|v| v.as_slice()).collect();
        for value in [0u64, 1, 0x8000_0000, 0x4000_0000, 0xffff_ffff, 1 << 63, 0x4000_0000_0000_0001, 0xc000_0000_c000_0001, u64::MAX] {
            for count in [0u64, 1, 5, 31, 32, 33, 63, 64, 0x141] {
                under_every_condition(&list, &[], &|c| {
                    c.reg[RAX] = value;
                    c.reg[RBX] = value ^ 1;
                    c.reg[crate::cpu::RCX] = count;
                });
            }
        }
    }

    #[test]
    fn rotations_where_their_flags_are_not_read_and_where_they_are() {
        // ROL and ROR by constants, by one and by CL, of EAX and RAX: followed by an
        // instruction that writes all the flags (translated: the block goes on through
        // the rotation), and followed at once by a jump that reads them (not
        // translated: the interpreter's). Either way the end is the interpreter's.
        let mut list: Vec<Vec<u8>> = Vec::new();
        for field in [0u8, 1] {
            for n in [0u8, 1, 7, 13, 31, 32, 33, 63, 64] {
                for tail in [&[0x39, 0xd8][..], &[][..], &[0x89, 0xc7, 0x85, 0xff][..]] {
                    for rex in [&[][..], &[0x48][..]] {
                        let mut v = rex.to_vec();
                        v.extend([0xc1, 0xc0 | field << 3, n]);
                        v.extend(tail);
                        list.push(v);
                    }
                }
            }
            for tail in [&[0x39, 0xd8][..], &[][..]] {
                for first in [&[0xd1][..], &[0x48, 0xd1][..], &[0xd3][..], &[0x48, 0xd3][..]] {
                    let mut v = first.to_vec();
                    v.push(0xc0 | field << 3);
                    v.extend(tail);
                    list.push(v);
                }
            }
        }
        let list: Vec<&[u8]> = list.iter().map(|v| v.as_slice()).collect();
        for value in [1u64, 0x8000_0001, 0x1234_5678_9abc_def0, 1 << 63, u64::MAX - 1] {
            for count in [0u64, 1, 13, 31, 32, 63, 64, 0x7f] {
                under_every_condition(&list, &[], &|c| {
                    c.reg[RAX] = value;
                    c.reg[RBX] = 0x1234;
                    c.reg[crate::cpu::RCX] = count;
                });
            }
        }
        // That a rotation whose flags die is in a block, and one whose flags are read
        // is not: rol eax, 7; cmp eax, ebx; jne; ... against rol eax, 7; jc ...
        let block_of = |code: &[u8]| {
            let m = guest(code, &[]);
            translate(&m, CODE, false).map(|b| b.starts.len())
        };
        assert_eq!(block_of(&[0xc1, 0xc0, 0x07, 0x39, 0xd8, 0x75, 0x00, 0x0f, 0x05]), Some(3));
        // (Until R284 the second was not in a block and the third made none: now the
        // rotation says its carry beside the record, and the jump that reads it is
        // where the block ends.)
        assert_eq!(block_of(&[0x89, 0xd8, 0xc1, 0xc0, 0x07, 0x72, 0x00, 0x0f, 0x05]), Some(2));
        assert_eq!(block_of(&[0xc1, 0xc0, 0x07, 0x72, 0x00, 0x0f, 0x05]), Some(1));
        // A shift by CL between may leave the flags: the rotation's are not dead.
        assert_eq!(block_of(&[0x89, 0xd8, 0xc1, 0xc0, 0x07, 0xd3, 0xe0, 0x0f, 0x05]), Some(3));
    }

    #[test]
    fn rotations_that_say_their_carry_and_overflow() {
        // (R284.) ROL and ROR of EAX and RAX by constants, by one and by CL, where
        // their flags are read: after nothing (RFLAGS has the flags, clear or all
        // set), after a comparison, an addition, a test, a shift, a bit test, INC,
        // ADC and another rotation (each a record of its own kind, or what is said
        // beside one); and before nothing, a bit test (which gives the carry again),
        // DEC and ADC (which read the carry given), SETO, and a rotation by more
        // than one (which leaves the overflow given). Each under every condition,
        // held to the interpreter.
        let before: [&[u8]; 9] = [&[], &[0x39, 0xd3], &[0x01, 0xd3], &[0x85, 0xdb], &[0xc1, 0xe3, 0x03], &[0x0f, 0xba, 0xe3, 0x05], &[0xff, 0xc3], &[0x48, 0x11, 0xd3], &[0xd1, 0xc3]];
        let after: [&[u8]; 6] = [&[], &[0x0f, 0xba, 0xe3, 0x02], &[0xff, 0xcb], &[0x11, 0xd3], &[0x0f, 0x90, 0xc3], &[0x48, 0xc1, 0xcb, 0x05]];
        let mut turns: Vec<Vec<u8>> = Vec::new();
        for field in [0u8, 1] {
            for rex in [&[][..], &[0x48][..]] {
                for n in [0u8, 1, 5, 31, 32, 63] {
                    turns.push([rex, &[0xc1, 0xc0 | field << 3, n]].concat());
                }
                turns.push([rex, &[0xd1, 0xc0 | field << 3]].concat());
                turns.push([rex, &[0xd3, 0xc0 | field << 3]].concat());
            }
        }
        for b in before {
            for a in after {
                let list: Vec<Vec<u8>> = turns.iter().map(|t| [b, t.as_slice(), a].concat()).collect();
                let list: Vec<&[u8]> = list.iter().map(|v| v.as_slice()).collect();
                for (value, flags) in [(0x8000_0001u64, 0x202u64), (0x4000_0000_c000_0002, 0xad7), (0x9234_5678_1abc_def1, 0x202)] {
                    for count in [0u64, 1, 37] {
                        under_every_condition(&list, &[], &|c| {
                            c.reg[RAX] = value;
                            c.reg[RBX] = 0x7fff_ffff;
                            c.reg[RDX] = 0x8000_0001;
                            c.reg[crate::cpu::RCX] = count;
                            c.rflags = flags;
                            // With no record its two other words are whatever was
                            // left: a rotation that told "no record" of its carry
                            // without saying the flags are kept would have them
                            // read as a shift's operands.
                            c.flag_rec = [0, 0x8000_0000_0000_0001, 7];
                        });
                    }
                }
            }
        }
        // And they are in blocks: ror rax, cl; ret, which is how numpy's random
        // numbers turn a word, was the interpreter's a million times in the numbers
        // work (R283).
        let block_of = |code: &[u8]| {
            let m = guest(code, &[]);
            translate(&m, CODE, false).map(|b| b.starts.len())
        };
        assert_eq!(block_of(&[0x48, 0xd3, 0xc8, 0xc3]), Some(2));
        assert_eq!(block_of(&[0xd1, 0xc0, 0x70, 0x00, 0x0f, 0x05]), Some(1));
    }

    #[test]
    fn shrd_where_its_flags_are_not_read_and_where_they_are() {
        // SHRD by a constant (R123) and SHLD (R125), of EAX and RAX with EBX and
        // with itself (which is how OpenSSL writes a rotation): followed by an
        // instruction that writes all the flags (translated), by nothing, and by a
        // move and a test.
        let mut list: Vec<Vec<u8>> = Vec::new();
        for (op, modrm) in [(0xacu8, 0xd8u8), (0xac, 0xc0), (0xa4, 0xd8), (0xa4, 0xc0)] {
            for n in [0u8, 1, 7, 13, 31, 32, 33, 63, 64] {
                // (The last: another SHRD after it, which is before the jump that
                // reads the flags and so is the interpreter's. The first is then
                // not in a block either: its flags would be nobody's at the
                // block's end. Found by SHA-512's rounds under the check.)
                for tail in [&[0x39, 0xd8][..], &[][..], &[0x89, 0xc7, 0x85, 0xff][..], &[0x0f, 0xac, 0xd8, 0x03][..]] {
                    for rex in [&[][..], &[0x48][..]] {
                        let mut v = rex.to_vec();
                        v.extend([0x0f, op, modrm, n]);
                        v.extend(tail);
                        list.push(v);
                    }
                }
            }
        }
        let list: Vec<&[u8]> = list.iter().map(|v| v.as_slice()).collect();
        for value in [1u64, 0x8000_0001, 0x1234_5678_9abc_def0, 1 << 63, u64::MAX - 1] {
            for other in [0x1234u64, 0xdead_beef_0bad_f00d, u64::MAX] {
                under_every_condition(&list, &[], &|c| {
                    c.reg[RAX] = value;
                    c.reg[RBX] = other;
                });
            }
        }
        let block_of = |code: &[u8]| {
            let m = guest(code, &[]);
            translate(&m, CODE, false).map(|b| b.starts.len())
        };
        // shrd eax, ebx, 7; cmp eax, ebx; jne: in the block. Before a jump on the
        // carry, by nothing, of 16 bits, and of memory: the interpreter's.
        assert_eq!(block_of(&[0x0f, 0xac, 0xd8, 0x07, 0x39, 0xd8, 0x75, 0x00, 0x0f, 0x05]), Some(3));
        assert_eq!(block_of(&[0x0f, 0xa4, 0xd8, 0x07, 0x39, 0xd8, 0x75, 0x00, 0x0f, 0x05]), Some(3));
        assert_eq!(block_of(&[0x0f, 0xa4, 0xd8, 0x07, 0x0f, 0xac, 0xd8, 0x03, 0x72, 0x00, 0x0f, 0x05]), None);
        // After an addition, whose flags the host had (found by OpenSSL's rounds:
        // the translator's own check of what it reasoned stopped it).
        assert_eq!(block_of(&[0x01, 0xd8, 0x0f, 0xac, 0xd8, 0x07, 0x39, 0xd8, 0x75, 0x00, 0x0f, 0x05]), Some(4));
        assert_eq!(block_of(&[0x0f, 0xac, 0xd8, 0x07, 0x72, 0x00, 0x0f, 0x05]), None);
        assert_eq!(block_of(&[0x0f, 0xac, 0xd8, 0x07, 0x0f, 0xac, 0xd8, 0x03, 0x72, 0x00, 0x0f, 0x05]), None);
        assert_eq!(block_of(&[0x0f, 0xac, 0xd8, 0x20, 0x39, 0xd8, 0x75, 0x00, 0x0f, 0x05]), None);
        assert_eq!(block_of(&[0x66, 0x0f, 0xac, 0xd8, 0x07, 0x39, 0xd8, 0x75, 0x00, 0x0f, 0x05]), None);
        assert_eq!(block_of(&[0x0f, 0xac, 0x18, 0x07, 0x39, 0xd8, 0x75, 0x00, 0x0f, 0x05]), None);
    }

    #[test]
    fn bit_scans_and_negation() {
        // BSF, BSR, and both with F3h in front (the same, on a CPU without TZCNT and
        // LZCNT), of EBX and RBX into EAX and RAX, of memory; of a zero the register is
        // left. NEG of EAX and of RAX.
        let list: &[&[u8]] = &[
            &[0x0f, 0xbc, 0xc3],
            &[0x0f, 0xbd, 0xc3],
            &[0x48, 0x0f, 0xbc, 0xc3],
            &[0x48, 0x0f, 0xbd, 0xc3],
            &[0xf3, 0x0f, 0xbc, 0xc3],
            &[0xf3, 0x48, 0x0f, 0xbd, 0xc3],
            &[0x0f, 0xbc, 0x06],
            &[0x48, 0x0f, 0xbd, 0x06],
            &[0x48, 0x0f, 0xbc, 0xc0],
            &[0x48, 0x0f, 0xbd, 0xdb],
            &[0xf7, 0xd8],
            &[0x48, 0xf7, 0xd8],
            &[0xf7, 0xdb],
        ];
        for value in [0u64, 1, 0x80, 0x8000_0000, 0x1_0000_0000, 1 << 63, 0xffff_0000_0000_0000, 0x7fff_ffff, u64::MAX] {
            under_every_condition(list, &value.to_le_bytes(), &|c| {
                c.reg[RAX] = 0x1122_3344_5566_7788;
                c.reg[RBX] = value;
                c.reg[RSI] = DATA;
            });
            under_every_condition(&[&[0xf7, 0xd8], &[0x48, 0xf7, 0xd8]], &[], &|c| c.reg[RAX] = value);
        }
    }

    #[test]
    fn movbe_as_a_haswell() {
        // R278. MOVBE of 32 and 64 bits from memory and to it, into the low and
        // the high registers, by a base, a displacement and an index; each under
        // every condition (it leaves the flags). The thread is a Haswell.
        const SHUT: u64 = DATA + 0x10_0000;
        const VALUE: u64 = 0x8000_0001_8000_0003;
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let list: &[&[u8]] = &[
            &[0x0f, 0x38, 0xf0, 0x06],             // movbe eax, [rsi]
            &[0x48, 0x0f, 0x38, 0xf0, 0x06],       // movbe rax, [rsi]
            &[0x44, 0x0f, 0x38, 0xf0, 0x46, 0x08], // movbe r8d, [rsi+8]
            &[0x4c, 0x0f, 0x38, 0xf0, 0x7e, 0x03], // movbe r15, [rsi+3]
            &[0x48, 0x0f, 0x38, 0xf0, 0x1c, 0x0e], // movbe rbx, [rsi+rcx]
            &[0x48, 0x0f, 0x38, 0xf0, 0x36],       // movbe rsi, [rsi]
            &[0x0f, 0x38, 0xf1, 0x06],             // movbe [rsi], eax
            &[0x48, 0x0f, 0x38, 0xf1, 0x5e, 0x08], // movbe [rsi+8], rbx
            &[0x4c, 0x0f, 0x38, 0xf1, 0x7e, 0x05], // movbe [rsi+5], r15
            &[0x44, 0x0f, 0x38, 0xf1, 0x04, 0x4e], // movbe [rsi+rcx*2], r8d
            &[0x48, 0x0f, 0x38, 0xf1, 0x36],       // movbe [rsi], rsi
        ];
        let data: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37).wrapping_add(0x81)).collect();
        for code in list {
            assert!(translate(&guest(code, &[]), CODE, false).is_some(), "{code:02x?}");
        }
        for seed in [0x0123_4567_89ab_cdefu64, 0x8000_0000_0000_0001, u64::MAX, 0] {
            under_every_condition(list, &data, &|c| {
                // (Not RSP: a block is begun only with it in the guest's memory.)
                for r in (0..16).filter(|&r| r != 4) {
                    c.reg[r] = seed.rotate_left(r as u32 * 5) ^ r as u64;
                }
                (c.reg[RSI], c.reg[crate::cpu::RCX]) = (DATA, 9);
            });
        }
        // What they make: the bytes in the other order, the upper half of the
        // register cleared by the one of 32 bits, and nothing but the operand's
        // bytes written.
        let code = [&[0x0fu8, 0x38, 0xf0, 0x06][..], &[0x48, 0x0f, 0x38, 0xf0, 0x5e, 0x08], &[0x0f, 0x38, 0xf1, 0x46, 0x10], &[0x48, 0x0f, 0x38, 0xf1, 0x5e, 0x18], &[0x0f, 0x05]].concat();
        let (c, m) = checked(&code, &data, &|c| (c.reg[RAX], c.reg[RBX], c.reg[RSI]) = (u64::MAX, 7, DATA));
        let word = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        assert_eq!(c.reg[RAX], (word(0) as u32).swap_bytes() as u64);
        assert_eq!(c.reg[RBX], word(8).swap_bytes());
        let mut there = [0u8; 16];
        m.read_bytes(DATA + 16, &mut there).unwrap();
        assert_eq!(u64::from_le_bytes(there[..8].try_into().unwrap()), word(16) & !0xffff_ffff | (c.reg[RAX] as u32).swap_bytes() as u64);
        assert_eq!(u64::from_le_bytes(there[8..].try_into().unwrap()), c.reg[RBX].swap_bytes());
        // The one of 32 bits reads four bytes and no more: the last four that
        // may be read (a host's page is 16,384 bytes; nothing is after this one).
        let mut m = guest(&[0x0f, 0x38, 0xf0, 0x07, 0x0f, 0x05], &data);
        m.map(SHUT, 16384, R | W).unwrap();
        m.write_bytes(SHUT + 16380, &[1, 2, 3, 4]).unwrap();
        let mut jit = Jit::new(true, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE, &|c| c.reg[crate::cpu::RDI] = SHUT + 16380);
        assert_eq!((c.reg[RAX], jit.stats.checked), (0x0102_0304, 1));
        // What is not read: of 16 bits, between two registers, with RSP, and
        // CRC32, which is these opcodes with F2h.
        for code in [&[0x66u8, 0x0f, 0x38, 0xf0, 0x06][..], &[0x0f, 0x38, 0xf0, 0xc3], &[0x0f, 0x38, 0xf1, 0xc3], &[0x48, 0x0f, 0x38, 0xf0, 0x26], &[0x48, 0x0f, 0x38, 0xf1, 0x26], &[0xf2, 0x0f, 0x38, 0xf0, 0x06], &[0xf2, 0x0f, 0x38, 0xf1, 0x06], &[0xf0, 0x0f, 0x38, 0xf1, 0x06]] {
            assert!(translate(&guest(code, &[]), CODE, false).is_none(), "{code:02x?}");
        }
        // One that faults, after a comparison: the load where nothing may be
        // read and the store where nothing may be written. The fault is the
        // guest's at the MOVBE, the register and memory as they were, and the
        // flags the comparison's (MOVBE writes none, so its record is kept).
        for (movbe, access) in [(&[0x48u8, 0x0f, 0x38, 0xf0, 0x07][..], Access::Read), (&[0x0f, 0x38, 0xf0, 0x07], Access::Read), (&[0x48, 0x0f, 0x38, 0xf1, 0x07], Access::Write), (&[0x0f, 0x38, 0xf1, 0x47, 0x04], Access::Write)] {
            for by_blocks in [false, true] {
                let code = [&[0x39u8, 0xc8][..], movbe, &[0x0f, 0x05]].concat();
                let mut m = guest(&code, &data);
                m.map(SHUT, 4096, R | W).unwrap();
                m.write_bytes(SHUT, &VALUE.to_le_bytes()).unwrap();
                m.protect(SHUT, 4096, if access == Access::Read { 0 } else { R }).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                (c.reg[RAX], c.reg[crate::cpu::RCX], c.reg[crate::cpu::RDI]) = (1, 2, SHUT);
                let stop = if by_blocks {
                    let mut jit = Jit::new(false, 1).unwrap();
                    let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("{movbe:02x?}: it went on") };
                    assert!(jit.stats.entered >= 1);
                    cpu::settle(&mut c);
                    stop
                } else {
                    cpu::step(&mut c, &mut m).unwrap();
                    cpu::step(&mut c, &mut m).expect_err("a fault")
                };
                let Stop::Fault(f) = stop else { panic!("{movbe:02x?}: {stop:?}") };
                assert_eq!((f.access, c.rip, c.reg[RAX], c.rflags & 0x8d5), (access, CODE + 2, 1, 0x95), "{movbe:02x?}, by blocks {by_blocks}");
                if access == Access::Write {
                    m.protect(SHUT, 4096, R | W).unwrap();
                    let mut there = [0u8; 8];
                    m.read_bytes(SHUT, &mut there).unwrap();
                    assert_eq!(u64::from_le_bytes(there), VALUE, "{movbe:02x?}");
                }
            }
        }
        // And to a CPU that is no Haswell it is not read at all.
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        for code in list {
            assert!(translate(&guest(code, &[]), CODE, false).is_none(), "{code:02x?}");
        }
    }

    #[test]
    fn extractions_of_an_element() {
        // (R287.) PEXTRB, PEXTRW, PEXTRD, PEXTRQ and EXTRACTPS, behind 66h and
        // behind VEX: from XMM1 and XMM9, to RAX, RBX and R10 and to memory at
        // two distances; every element named, and bytes larger than there are
        // elements. And PEXTRW's older form, to a register.
        let mut list: Vec<(Vec<u8>, usize)> = Vec::new();
        for by in [0u8, 1, 2, 3, 5, 7, 8, 15, 0x5a, 0xff] {
            for x in [1u8, 9] {
                for to in [Ok(0u8), Ok(3), Ok(10), Err(0u8), Err(0x3b)] {
                    let (b, modrm, at) = match to {
                        Ok(r) => (r >> 3, 0xc0 | (x & 7) << 3 | r & 7, None),
                        Err(at) => (0, 0x46 | (x & 7) << 3, Some(at)),
                    };
                    for op in [0x14u8, 0x15, 0x16, 0x17] {
                        for w in [false, true] {
                            if w && op != 0x16 {
                                continue;
                            }
                            let rex = 0x40 | (w as u8) << 3 | (x >> 3) << 2 | b;
                            let mut legacy = vec![0x66];
                            if rex != 0x40 {
                                legacy.push(rex);
                            }
                            legacy.extend([0x0f, 0x3a, op, modrm]);
                            legacy.extend(at);
                            legacy.push(by);
                            list.push((legacy, 1));
                            let mut behind = vex3(3, 1, false, op, x, 0, to);
                            behind[2] |= (w as u8) << 7;
                            behind.push(by);
                            list.push((behind, 1));
                        }
                    }
                    if let Ok(r) = to {
                        // pextrw r, x, by: the register is in the field.
                        let rex = 0x40 | (r >> 3) << 2 | x >> 3;
                        let mut legacy = vec![0x66];
                        if rex != 0x40 {
                            legacy.push(rex);
                        }
                        legacy.extend([0x0f, 0xc5, 0xc0 | (r & 7) << 3 | x & 7, by]);
                        list.push((legacy, 1));
                        let mut behind = vex3(1, 1, false, 0xc5, r, 0, Ok(x));
                        behind.push(by);
                        list.push((behind, 1));
                    }
                }
            }
        }
        let data: Vec<u8> = (0..256u64).map(|i| (telling(i / 8 + 900) >> (8 * (i % 8))) as u8).collect();
        let n = sse(&list, 2, &|_| data.clone(), &|case, c| {
            c.reg[RSI] = DATA + 64;
            (c.reg[RAX], c.reg[RBX], c.reg[10]) = (u64::MAX, 0x1111_2222_3333_4444, 0xaaaa_bbbb_cccc_dddd);
            for i in 0..32 {
                c.xmm[i] = telling(i as u64 + 31 * case as u64 + 3);
                c.ymm[i] = telling(i as u64 + 200);
            }
        });
        assert_eq!(n as usize, list.len() * 2);
        // To memory no byte more than the element is written (`sse` holds memory
        // to the interpreter only where the interpreter wrote): the bytes on
        // both sides of it stay as they were.
        for (op, w, bytes) in [(0x14u8, false, 1usize), (0x15, false, 2), (0x16, false, 4), (0x17, false, 4), (0x16, true, 8)] {
            let mut code = vec![0x66];
            if w {
                code.push(0x48);
            }
            code.extend([0x0f, 0x3a, op, 0x4e, 0x08, 0x00, 0x0f, 0x05]);
            let (_, m) = checked(&code, &[0x55; 64], &|c| {
                c.reg[RSI] = DATA + 16;
                (c.xmm[2], c.xmm[3]) = (0x8877_6655_4433_2211, 0xffee_ddcc_bbaa_0099);
            });
            let mut got = [0u8; 24];
            m.read_bytes(DATA + 16, &mut got).unwrap();
            let mut want = [0x55u8; 24];
            want[8..8 + bytes].copy_from_slice(&0x8877_6655_4433_2211u64.to_le_bytes()[..bytes]);
            assert_eq!(got, want, "opcode {op:#x}, {bytes} bytes");
        }
        // Not translated: into RSP; of 256 bits; W where it says nothing of quads;
        // without 66h; PEXTRW's older form from memory or into RSP, or without
        // 66h (of an MMX register); behind VEX with a first source named.
        for not in [
            &[0x66u8, 0x0f, 0x3a, 0x16, 0xcc, 0x01, 0x0f, 0x05][..],
            &[0xc4, 0xe3, 0x7d, 0x16, 0xc8, 0x01, 0x0f, 0x05],
            &[0xc4, 0xe3, 0xf9, 0x14, 0xc8, 0x01, 0x0f, 0x05],
            &[0x0f, 0x3a, 0x16, 0xc8, 0x01, 0x0f, 0x05],
            &[0x66, 0x0f, 0xc5, 0x06, 0x01, 0x0f, 0x05],
            &[0x66, 0x0f, 0xc5, 0xe1, 0x01, 0x0f, 0x05],
            &[0x0f, 0xc5, 0xc1, 0x01, 0x0f, 0x05],
            &[0xc4, 0xe3, 0x71, 0x16, 0xc8, 0x01, 0x0f, 0x05],
            &[0xc5, 0xf1, 0xc5, 0xc1, 0x01, 0x0f, 0x05],
        ] {
            assert!(translate(&guest(not, &[]), CODE, false).is_none(), "{not:02x?}");
        }
    }

    #[test]
    fn masked_moves() {
        // R280. VMASKMOVPS and VMASKMOVPD from memory and to it (an Ivy Bridge's
        // too), VPMASKMOVD and VPMASKMOVQ (a Haswell's): of 128 and of 256 bits,
        // the mask the register written, another, a high one; at four distances,
        // two of them no multiple of anything. By blocks checked, by blocks
        // joined, and by ordered blocks; with masks of every kind, with every
        // element named and with none.
        const SHUT: u64 = DATA + 0x10_0000;
        let data: Vec<u8> = (0..4096u64).map(|i| (telling(i / 8 + 500) >> (8 * (i % 8))) as u8).collect();
        let with_w = |mut code: Vec<u8>| {
            code[2] |= 0x80;
            code
        };
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            let (mut code, mut programs) = (Vec::new(), Vec::new());
            for long in [false, true] {
                for (reg, v) in [(1, 2), (1, 1), (9, 10), (2, 1)] {
                    for at in [0u8, 8, 5, 0x3b] {
                        let mut forms: Vec<Vec<u8>> = [0x2c, 0x2d, 0x2e, 0x2f].iter().map(|&op| vex3(2, 1, long, op, reg, v, Err(at))).collect();
                        if haswell {
                            for op in [0x8c, 0x8e] {
                                forms.push(vex3(2, 1, long, op, reg, v, Err(at)));
                                forms.push(with_w(vex3(2, 1, long, op, reg, v, Err(at))));
                            }
                        }
                        for form in forms {
                            programs.push(CODE + code.len() as u64);
                            code.extend(form);
                            code.extend([0x0f, 0x05]);
                        }
                    }
                }
            }
            for (check, ordered) in [(true, false), (false, false), (false, true)] {
                let mut m = guest(&code, &data);
                let mut jit = Jit::new(check, 1).unwrap();
                jit.ordered = ordered;
                for kind in 0..5u64 {
                    for &rip in &programs {
                        assert_eq!(translate(&m, rip, ordered).map(|b| b.starts.len()), Some(1), "at {:#x}", rip - CODE);
                        both(&mut jit, &mut m, rip, &|c| {
                            c.reg[RSI] = DATA + 64;
                            for i in 0..32 {
                                c.xmm[i] = telling(i as u64 + 7 * kind);
                                c.ymm[i] = telling(i as u64 + 7 * kind + 100);
                            }
                            // Every element named, and none.
                            for i in [2, 3, 4, 5, 20, 21] {
                                match kind {
                                    3 => (c.xmm[i], c.ymm[i]) = (c.xmm[i] | 0x8000_0000_8000_0000, c.ymm[i] | 0x8000_0000_8000_0000),
                                    4 => (c.xmm[i], c.ymm[i]) = (c.xmm[i] & 0x7fff_ffff_7fff_ffff, c.ymm[i] & 0x7fff_ffff_7fff_ffff),
                                    _ => {}
                                }
                            }
                        });
                    }
                }
                assert!(jit.stats.entered as usize >= 5 * programs.len());
            }
        }
        // Said outright. vmaskmovps ymm1, ymm2, [rsi] with the singles 0, 3 and 5
        // named has those of memory and nothing in the rest; of 128 bits the
        // upper half is nothing after.
        let word = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        let mask = |c: &mut Cpu| (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (0x7fff_ffff_8000_0000, 0x8000_0000_0000_0001, 0xffff_ffff_7fff_ffff, 0x7000_0000_7000_0000);
        let mut code = vex3(2, 1, true, 0x2c, 1, 2, Err(0));
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            mask(c);
        });
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], [word(0) & 0xffff_ffff, word(8) & !0xffff_ffff, word(16) & !0xffff_ffff, 0]);
        assert_eq!(c.in_use, 6);
        let mut code = vex3(2, 1, false, 0x2c, 1, 2, Err(0));
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            mask(c);
            (c.ymm[2], c.ymm[3]) = (5, 6);
        });
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], [word(0) & 0xffff_ffff, word(8) & !0xffff_ffff, 0, 0]);
        // vmaskmovpd [rsi + 8], ymm2, ymm1 with the doubles 1 and 2 named writes
        // those two of YMM1 and not a byte beside them.
        let mut code = vex3(2, 1, true, 0x2f, 1, 2, Err(8));
        code.extend([0x0f, 0x05]);
        let (_, m) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            mask(c);
            (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]) = (11, 12, 13, 14);
        });
        let mut there = [0u8; 48];
        m.read_bytes(DATA, &mut there).unwrap();
        let after: Vec<u64> = there.chunks(8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).collect();
        assert_eq!(after, [word(0), word(8), 12, 13, word(32), word(40)]);
        // And vmaskmovps [rsi + 8], ymm2, ymm1 the singles 0, 3 and 5.
        let mut code = vex3(2, 1, true, 0x2e, 1, 2, Err(8));
        code.extend([0x0f, 0x05]);
        let (_, m) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            mask(c);
            (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]) = (0x2222_2222_1111_1111, 0x4444_4444_3333_3333, 0x6666_6666_5555_5555, 0x8888_8888_7777_7777);
        });
        m.read_bytes(DATA, &mut there).unwrap();
        let after: Vec<u64> = there.chunks(8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).collect();
        let (low, high) = (0xffff_ffffu64, !0xffff_ffffu64);
        assert_eq!(after, [word(0), word(8) & high | 0x1111_1111, word(16) & low | 0x4444_4444 << 32, word(24) & low | 0x6666_6666 << 32, word(32), word(40)]);

        // What begins no block: between registers, the floats' with W, without
        // 66h, the legacy bytes; and VPMASKMOV to a CPU that is no Haswell.
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            for op in [0x2c, 0x2d, 0x2e, 0x2f, 0x8c, 0x8e] {
                for long in [false, true] {
                    assert_eq!(begun(&vex3(2, 1, long, op, 1, 2, Err(0))), op < 0x80 || haswell, "{op:02x}");
                    assert_eq!(begun(&with_w(vex3(2, 1, long, op, 1, 2, Err(0)))), op >= 0x80 && haswell, "{op:02x} with W");
                    assert!(!begun(&vex3(2, 1, long, op, 1, 2, Ok(3))), "{op:02x} between registers");
                    assert!(!begun(&vex3(2, 0, long, op, 1, 2, Err(0))), "{op:02x} without 66h");
                    assert!(!begun(&vex3(2, 2, long, op, 1, 2, Err(0))), "{op:02x} with F3h");
                }
                assert!(!begun(&[0x66, 0x0f, 0x38, op, 0x0e]), "{op:02x} without VEX");
            }
        }

        // At the end of what is mapped, where nothing is mapped, and where
        // nothing may be written (a host's page is 16,384 bytes; nothing is
        // after this one): by the interpreter and by blocks the same fault or
        // none, the same registers and the same memory. `named` is which of the
        // eight singles' top bits are set in the mask.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let outcome = |form: &[u8], named: u8, rsi: u64, shut: bool, by_blocks: bool| {
            let code = [form, &[0x0f, 0x05]].concat();
            let mut m = guest(&code, &data);
            m.map(SHUT, 16384, R | W).unwrap();
            m.write_bytes(SHUT + 16384 - 4096, &data).unwrap();
            if shut {
                m.protect(SHUT, 16384, R).unwrap();
            }
            let mut c = Cpu::new(CODE, DATA + 4096);
            c.reg[RSI] = rsi;
            for i in 0..32 {
                c.xmm[i] = telling(i as u64 + 900) & 0x7fff_ffff_7fff_ffff;
                c.ymm[i] = telling(i as u64 + 950) & 0x7fff_ffff_7fff_ffff;
            }
            for e in (0..8).filter(|e| named >> e & 1 != 0) {
                let half = if e < 4 { &mut c.xmm } else { &mut c.ymm };
                half[4 + (e % 4) / 2] |= 1 << (31 + 32 * (e % 2));
            }
            let stop = if by_blocks {
                let mut jit = Jit::new(false, 1).unwrap();
                let stop = match jit.run(&mut c, &mut m) {
                    Event::Syscall => None,
                    Event::Stop(stop) => Some(stop),
                    _ => panic!("{form:02x?}: neither a fault nor the end"),
                };
                assert!(jit.stats.entered >= 1, "{form:02x?}");
                cpu::settle(&mut c);
                stop
            } else {
                loop {
                    match cpu::step(&mut c, &mut m) {
                        Ok(Step::Syscall) => break None,
                        Ok(_) => {}
                        Err(stop) => break Some(stop),
                    }
                }
            };
            m.protect(SHUT, 16384, R | W).unwrap();
            let mut there = vec![0u8; 16384];
            m.read_bytes(SHUT, &mut there).unwrap();
            (stop, c.rip, [c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], there)
        };
        let mut forms: Vec<(Vec<u8>, bool)> = Vec::new();
        for long in [false, true] {
            for op in [0x2c, 0x2d, 0x2e, 0x2f, 0x8c, 0x8e] {
                forms.push((vex3(2, 1, long, op, 1, 2, Err(0)), long));
                if op >= 0x80 {
                    forms.push((with_w(vex3(2, 1, long, op, 1, 2, Err(0))), long));
                }
            }
        }
        for (form, long) in &forms {
            let store = matches!(form[3], 0x2e | 0x2f | 0x8e);
            let width = if *long { 32 } else { 16 };
            // (Which singles lie past the end: the upper half of them.)
            let past = if *long { 0xf0u8 } else { 0x0c };
            // (The last two lie across two of the guest's pages; the two before
            // them within one, at no multiple of anything.)
            for (rsi, shut) in [(SHUT + 16384 - width / 2, false), (SHUT + 16384, false), (SHUT + 16384 - 64, true), (SHUT + 8192 + 21, false), (SHUT + 8192 + 21, true), (SHUT + 16384 - 4096 - 12, false), (SHUT + 16384 - 4096 - 12, true)] {
                for named in [0u8, 0x03, 0x0f, 0x0c, 0x30, 0xc0, 0xc3, 0xff, 0x55, 0xaa] {
                    let alone = outcome(form, named, rsi, shut, false);
                    let blocks = outcome(form, named, rsi, shut, true);
                    assert_eq!(alone, blocks, "{form:02x?}, named {named:#x}, at {rsi:#x}, shut {shut}");
                    // A fault leaves the registers and memory as they were.
                    if alone.0.is_some() {
                        assert_eq!((alone.1, &alone.3[16384 - 4096..]), (CODE, &data[..]), "{form:02x?}, named {named:#x}");
                        assert!(alone.3[..16384 - 4096].iter().all(|&b| b == 0), "{form:02x?}, named {named:#x}");
                    }
                    // Nothing named is no fault anywhere; and at the end of
                    // what is mapped, nothing named past it is none.
                    let live = if *long { named } else { named & 0x0f };
                    if live == 0 || rsi == SHUT + 16384 - width / 2 && live & past == 0 {
                        assert_eq!(alone.0, None, "{form:02x?}, named {named:#x}, at {rsi:#x}");
                    }
                    if !store && shut {
                        assert_eq!(alone.0, None, "{form:02x?}: a load of what may be read");
                    }
                }
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn shifts_by_a_registers_count_packs_doubling_moves_and_vzeroall() {
        // R281.
        const SHUT: u64 = DATA + 0x10_0000;
        let fill = |c: &mut Cpu, seed: u64| {
            c.reg[RSI] = DATA;
            for i in 0..32 {
                c.xmm[i] = telling(i as u64 + seed);
                c.ymm[i] = telling(i as u64 + seed + 100);
            }
        };
        let run = |code: &[u8], programs: &[u64], data: &[u8], set: &dyn Fn(&mut Cpu)| {
            for check in [true, false] {
                let mut m = guest(code, data);
                let mut jit = Jit::new(check, 1).unwrap();
                for &rip in programs {
                    assert_eq!(translate(&m, rip, false).map(|b| b.starts.len()), Some(1), "at {:#x}", rip - CODE);
                    both(&mut jit, &mut m, rip, set);
                }
                assert!(jit.stats.entered as usize >= programs.len());
            }
        };
        let gather = |forms: Vec<Vec<u8>>| {
            let (mut code, mut programs) = (Vec::new(), Vec::new());
            for form in forms {
                programs.push(CODE + code.len() as u64);
                code.extend(form);
                code.extend([0x0f, 0x05]);
            }
            (code, programs)
        };
        // The eight shifts by a count: legacy, of XMM1 by XMM3, by itself, of
        // XMM9 by XMM11 and by 16 bytes of memory; behind VEX of 128 bits, and to
        // a Haswell of 256, the count in XMM3, in the register written, in a
        // high register and in memory at no multiple. The count is nothing, less
        // than each width, each width, more, and more than 64 bits' low byte
        // says; the 64 bits above it are not nothing.
        let shifts = [0xd1u8, 0xd2, 0xd3, 0xe1, 0xe2, 0xf1, 0xf2, 0xf3];
        let counts = [0u64, 1, 7, 8, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127, 128, 255, 256, 0x1_0000_0004, 1 << 63, u64::MAX];
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            let mut forms = Vec::new();
            for op in shifts {
                forms.extend([vec![0x66, 0x0f, op, 0xcb], vec![0x66, 0x0f, op, 0xc9], vec![0x66, 0x45, 0x0f, op, 0xcb], vec![0x66, 0x0f, op, 0x4e, 0x10]]);
                for long in [false, true] {
                    if long && !haswell {
                        continue;
                    }
                    for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(1)), (1, 3, Ok(3)), (9, 10, Ok(11)), (1, 2, Err(5)), (2, 2, Err(0x10))] {
                        forms.push(vex3(1, 1, long, op, reg, v, rm));
                    }
                }
            }
            let (code, programs) = gather(forms);
            for (i, &count) in counts.iter().enumerate() {
                let mut data = vec![0x5au8; 64];
                data[5..13].copy_from_slice(&count.to_le_bytes());
                data[16..24].copy_from_slice(&count.to_le_bytes());
                run(&code, &programs, &data, &|c| {
                    fill(c, i as u64 * 3);
                    // (XMM3 and XMM11 hold the count; XMM1 too, every other
                    // time, for the forms that shift a register by itself.)
                    (c.xmm[6], c.xmm[22]) = (count, count);
                    if i % 2 == 1 {
                        c.xmm[2] = count;
                    }
                });
            }
        }
        // Said outright: psllq xmm1, xmm3 by 4; psrad by 40 leaves the signs;
        // psrlw by 16 nothing; vpsrlq ymm1, ymm2, xmm3 by 1 moves all four.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let one = |form: &[u8], count: u64, value: [u64; 4]| {
            let code = [form, &[0x0f, 0x05]].concat();
            let (c, _) = checked(&code, &[], &|c| {
                (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]) = (value[0], value[1], 0, 0);
                (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (value[0], value[1], value[2], value[3]);
                (c.xmm[6], c.xmm[7]) = (count, 0xdead_beef);
            });
            [c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]]
        };
        let value = [0x8000_0001_0000_00ff, 0x7fff_ffff_ffff_fff0, 0xffff_0000_8000_0002, 3];
        assert_eq!(one(&[0x66, 0x0f, 0xf3, 0xcb], 4, value), [0x0000_0010_0000_0ff0, 0xffff_ffff_ffff_ff00, 0, 0]);
        assert_eq!(one(&[0x66, 0x0f, 0xe2, 0xcb], 40, value), [0xffff_ffff_0000_0000, 0x0000_0000_ffff_ffff, 0, 0]);
        assert_eq!(one(&[0x66, 0x0f, 0xd1, 0xcb], 16, value), [0, 0, 0, 0]);
        assert_eq!(one(&vex3(1, 1, true, 0xd3, 1, 2, Ok(3)), 1, value), [0x4000_0000_8000_007f, 0x3fff_ffff_ffff_fff8, 0x7fff_8000_4000_0001, 1]);
        assert_eq!(one(&vex3(1, 1, false, 0xd3, 1, 2, Ok(3)), 1, value), [0x4000_0000_8000_007f, 0x3fff_ffff_ffff_fff8, 0, 0]);
        // Of 256 bits the count in memory is 16 bytes and no more: the last 16
        // that may be read (a host's page is 16,384 bytes; nothing is after).
        let code = [&vex3(1, 1, true, 0xf3, 1, 2, Err(0))[..], &[0x0f, 0x05]].concat();
        let mut m = guest(&code, &[]);
        m.map(SHUT, 16384, R | W).unwrap();
        m.write_bytes(SHUT + 16384 - 16, &3u64.to_le_bytes()).unwrap();
        let mut jit = Jit::new(true, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE, &|c| {
            fill(c, 9);
            c.reg[RSI] = SHUT + 16384 - 16;
        });
        assert_eq!((c.xmm[2], c.ymm[3], jit.stats.checked), (telling(4 + 9) << 3, telling(5 + 9 + 100) << 3, 1));

        // The four packs of 256 bits, a Haswell's; the three doubling moves of
        // 256 bits, an Ivy Bridge's too.
        let packs: Vec<Vec<u8>> = [(1u8, 0x63u8), (1, 0x67), (1, 0x6b), (2, 0x2b)]
            .iter()
            .flat_map(|&(map, op)| [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(8)), (1, 1, Err(5))].map(|(reg, v, rm)| vex3(map, 1, true, op, reg, v, rm)))
            .collect();
        let doubling: Vec<Vec<u8>> = [(2u8, 0x12u8), (2, 0x16), (3, 0x12)]
            .iter()
            .flat_map(|&(pp, op)| [(1, Ok(3)), (1, Ok(1)), (9, Ok(11)), (1, Err(8)), (1, Err(5))].map(|(reg, rm)| vex3(1, pp, true, op, reg, 0, rm)))
            .collect();
        let data: Vec<u8> = (0..64u64).map(|i| (telling(i / 8 + 300) >> (8 * (i % 8))) as u8).collect();
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            let forms = if haswell { [packs.clone(), doubling.clone()].concat() } else { doubling.clone() };
            let (code, programs) = gather(forms);
            for seed in [1, 40, 77, 123] {
                run(&code, &programs, &data, &|c| fill(c, seed));
            }
        }
        // Said outright, as a Haswell: vpackssdw ymm1, ymm2, ymm3 has in each
        // half the four of YMM2's half and then the four of YMM3's, each cut to
        // what 16 bits hold; vmovddup ymm1, ymm3 the even doubles twice,
        // vmovsldup the even singles and vmovshdup the odd.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let regs = |c: &mut Cpu| {
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (0x0000_8000_0000_0001, 0xffff_7fff_ffff_ffff, 0x0001_0000_0000_7fff, 0x8000_0000_ffff_8000);
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (0x2222_2222_1111_1111, 0x4444_4444_3333_3333, 0x6666_6666_5555_5555, 0x8888_8888_7777_7777);
        };
        let made = |form: Vec<u8>| {
            let code = [&form[..], &[0x0f, 0x05]].concat();
            let (c, _) = checked(&code, &[], &regs);
            assert_eq!(c.in_use, 6);
            [c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]]
        };
        let cut = |q: u64| {
            let one = |d: u32| (d as i32).clamp(-32768, 32767) as u16 as u64;
            one(q as u32) | one((q >> 32) as u32) << 16
        };
        let mut c = Cpu::new(CODE, DATA + 4096);
        regs(&mut c);
        let pack = |a: &[u64], b: &[u64]| [cut(a[0]) | cut(a[1]) << 32, cut(b[0]) | cut(b[1]) << 32];
        let (low, high) = (pack(&c.xmm[4..6], &c.xmm[6..8]), pack(&c.ymm[4..6], &c.ymm[6..8]));
        assert_eq!(low[0], 0x8000_ffff_7fff_0001);
        assert_eq!(made(vex3(1, 1, true, 0x6b, 1, 2, Ok(3))), [low[0], low[1], high[0], high[1]]);
        assert_eq!(made(vex3(1, 3, true, 0x12, 1, 0, Ok(3))), [0x2222_2222_1111_1111, 0x2222_2222_1111_1111, 0x6666_6666_5555_5555, 0x6666_6666_5555_5555]);
        assert_eq!(made(vex3(1, 2, true, 0x12, 1, 0, Ok(3))), [0x1111_1111_1111_1111, 0x3333_3333_3333_3333, 0x5555_5555_5555_5555, 0x7777_7777_7777_7777]);
        assert_eq!(made(vex3(1, 2, true, 0x16, 1, 0, Ok(3))), [0x2222_2222_2222_2222, 0x4444_4444_4444_4444, 0x6666_6666_6666_6666, 0x8888_8888_8888_8888]);

        // VZEROALL, to either CPU: every register nothing, and a register kept
        // from before it in the block is nothing after:
        //   vmovups ymm1, [rsi]; vzeroall; vmovups [rsi + 32], ymm1; syscall
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            let (c, _) = checked(&[0xc5, 0xfc, 0x77, 0x0f, 0x05], &[], &|c| fill(c, 5));
            assert!(c.xmm.iter().chain(&c.ymm).all(|&x| x == 0));
            let (c, m) = checked(&[0xc5, 0xfc, 0x10, 0x0e, 0xc5, 0xfc, 0x77, 0xc5, 0xfc, 0x11, 0x4e, 0x20, 0x0f, 0x05], &data, &|c| fill(c, 5));
            assert!(c.xmm.iter().chain(&c.ymm).all(|&x| x == 0));
            let mut there = [0xffu8; 32];
            m.read_bytes(DATA + 32, &mut there).unwrap();
            assert_eq!(there, [0; 32]);
        }

        // What begins no block: the shifts and the packs of 256 bits to an Ivy
        // Bridge; to neither, a doubling move with a first source named,
        // VZEROALL and VZEROUPPER with a prefix or a register named, and the
        // shifts of the MMX registers (the same bytes without 66h).
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            for op in shifts {
                assert!(begun(&[0x66, 0x0f, op, 0xcb]) && begun(&vex3(1, 1, false, op, 1, 2, Ok(3))), "{op:02x}");
                assert_eq!(begun(&vex3(1, 1, true, op, 1, 2, Ok(3))), haswell, "{op:02x}");
                assert!(!begun(&[0x0f, op, 0xcb]) && !begun(&vex3(1, 0, false, op, 1, 2, Ok(3))) && !begun(&vex3(1, 2, true, op, 1, 2, Ok(3))), "{op:02x}");
            }
            for form in &packs {
                assert_eq!(begun(form), haswell, "{form:02x?}");
            }
            for form in &doubling {
                let mut named = form.clone();
                named[2] &= !0x08;
                assert!(begun(form) && !begun(&named), "{form:02x?}");
            }
            assert!(begun(&[0xc5, 0xfc, 0x77]) && begun(&[0xc5, 0xf8, 0x77]));
            for code in [[0xc5u8, 0xfd, 0x77], [0xc5, 0xfe, 0x77], [0xc5, 0xf4, 0x77], [0xc5, 0xf9, 0x77], [0xc5, 0xf0, 0x77]] {
                assert!(!begun(&code), "{code:02x?}");
            }
        }
        // Each at memory the guest has not: the fault is the guest's at the
        // instruction, the registers and their upper halves as they were.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        for one in [vec![0x66, 0x0f, 0xf3, 0x0e], vex3(1, 1, false, 0xd2, 1, 2, Err(0)), vex3(1, 1, true, 0xe2, 1, 2, Err(0)), vex3(1, 1, true, 0x6b, 1, 2, Err(0)), vex3(1, 1, true, 0x63, 1, 1, Err(0)), vex3(1, 3, true, 0x12, 1, 0, Err(0)), vex3(1, 2, true, 0x16, 1, 0, Err(0))] {
            let mut code = one.clone();
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = DATA + 16384;
                (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]) = (1, 2, 3, 4, 5, 6);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(c.reg[RSI], Access::Read)), "{one:02x?}");
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]), (CODE, 1, 2, 3, 4, 5, 6), "{one:02x?}");
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn integers_and_singles_and_shuffles_of_floats_of_256_bits() {
        // R282.
        const SHUT: u64 = DATA + 0x10_0000;
        let loud = f32::from_bits(0x7fa0_0001);
        let singles = [
            1.0f32, -1.0, 0.5, -0.5, 1.5, 2.5, -2.5, 3.5, 0.49999997, 0.0, -0.0, 1e-40, -1e-40, 8388609.0, 16777216.0, 2147483520.0, 2147483648.0, -2147483648.0, -2147483904.0, 4294967296.0, 3e38,
            -3e38, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, -f32::NAN, loud, 1.0 / 3.0, -7.9, 123456.7, -0.99999994, 2147483392.0,
        ];
        let ints = [0i32, 1, -1, 2, 16777216, 16777217, -16777217, 33554435, i32::MAX, i32::MIN, i32::MAX - 64, 0x7fff_ff40, 123456789, -123456789, 0x4000_0001, -0x4000_0001];
        let fill = |c: &mut Cpu, seed: usize, whole: bool| {
            c.reg[RSI] = DATA;
            let one = |k: usize| if whole { ints[k % ints.len()] as u32 as u64 } else { singles[k % singles.len()].to_bits() as u64 };
            for i in 0..32 {
                c.xmm[i] = one(i * 5 + seed) | one(i * 11 + seed * 3 + 1) << 32;
                c.ymm[i] = one(i * 7 + seed * 5 + 2) | one(i * 13 + seed * 7 + 3) << 32;
            }
        };
        let bytes = |seed: usize, whole: bool| -> Vec<u8> {
            (0..16).flat_map(|k| if whole { ints[(k * 3 + seed) % ints.len()].to_le_bytes() } else { singles[(k * 3 + seed) % singles.len()].to_le_bytes() }).collect()
        };
        let gather = |forms: Vec<Vec<u8>>| {
            let (mut code, mut programs) = (Vec::new(), Vec::new());
            for form in forms {
                programs.push(CODE + code.len() as u64);
                code.extend(form);
                code.extend([0x0f, 0x05]);
            }
            (code, programs)
        };
        let run = |code: &[u8], programs: &[u64], data: &[u8], set: &dyn Fn(&mut Cpu)| {
            for check in [true, false] {
                let mut m = guest(code, data);
                let mut jit = Jit::new(check, 1).unwrap();
                for &rip in programs {
                    assert_eq!(translate(&m, rip, false).map(|b| b.starts.len()), Some(1), "at {:#x}", rip - CODE);
                    both(&mut jit, &mut m, rip, set);
                }
                assert_eq!(jit.stats.faults, 0);
                assert!(jit.stats.entered as usize >= programs.len());
            }
        };
        // CVTDQ2PS, CVTPS2DQ, CVTTPS2DQ: xmm1, xmm2; xmm1, xmm1; xmm9, xmm10;
        // xmm1, [rsi + 0x10]; behind VEX of 128 bits and of 256, from memory at
        // no multiple. The same to an Ivy Bridge and to a Haswell. Every element
        // is each of the values in turn; held to the interpreter, MXCSR's flags
        // with the rest.
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            for (pre, pp) in [(None, 0u8), (Some(0x66u8), 1), (Some(0xf3), 2)] {
                let mut forms = Vec::new();
                for rest in [&[0x0f, 0x5b, 0xca][..], &[0x0f, 0x5b, 0xc9], &[0x45, 0x0f, 0x5b, 0xca], &[0x0f, 0x5b, 0x4e, 0x10]] {
                    forms.push(pre.into_iter().chain(rest.iter().copied()).collect());
                }
                for long in [false, true] {
                    for (reg, rm) in [(1, Ok(2)), (1, Ok(1)), (9, Ok(11)), (1, Err(5)), (2, Err(0x1c))] {
                        forms.push(vex3(1, pp, long, 0x5b, reg, 0, rm));
                    }
                }
                let (code, programs) = gather(forms);
                for seed in 0..32 {
                    run(&code, &programs, &bytes(seed, pp == 0), &|c| fill(c, seed, pp == 0));
                }
            }
        }
        // Said outright. MXCSR's flags: 1 invalid, 20h not exact.
        let made = |code: &[u8], from: [f32; 4]| {
            let (c, _) = checked(&[code, &[0x0f, 0x05]].concat(), &[], &|c| {
                (c.xmm[4], c.xmm[5]) = (from[0].to_bits() as u64 | (from[1].to_bits() as u64) << 32, from[2].to_bits() as u64 | (from[3].to_bits() as u64) << 32);
            });
            ([c.xmm[2] as u32, (c.xmm[2] >> 32) as u32, c.xmm[3] as u32, (c.xmm[3] >> 32) as u32], c.mxcsr & 0x3f)
        };
        // cvttps2dq xmm1, xmm2: cut off; what does not fit and what is not a
        // number are 8000_0000h and invalid.
        assert_eq!(made(&[0xf3, 0x0f, 0x5b, 0xca], [1.9, -1.9, 3e9, f32::NAN]), ([1, -1i32 as u32, 0x8000_0000, 0x8000_0000], 0x21));
        assert_eq!(made(&[0xf3, 0x0f, 0x5b, 0xca], [2147483520.0, -2147483648.0, -0.0, 7.0]), ([0x7fff_ff80, 0x8000_0000, 0, 7], 0));
        assert_eq!(made(&[0xf3, 0x0f, 0x5b, 0xca], [2147483648.0, 1.0, 2.0, 3.0]), ([0x8000_0000, 1, 2, 3], 1));
        assert_eq!(made(&[0xf3, 0x0f, 0x5b, 0xca], [0.5, 1.0, 2.0, 3.0]), ([0, 1, 2, 3], 0x20));
        // cvtps2dq xmm1, xmm2: to the nearest, the even of two as near.
        assert_eq!(made(&[0x66, 0x0f, 0x5b, 0xca], [2.5, 3.5, -2.5, -0.5]), ([2, 4, -2i32 as u32, 0], 0x20));
        assert_eq!(made(&[0x66, 0x0f, 0x5b, 0xca], [4.0, -4.0, 2147483648.0, -f32::NAN]), ([4, -4i32 as u32, 0x8000_0000, 0x8000_0000], 1));
        assert_eq!(made(&[0x66, 0x0f, 0x5b, 0xca], [4.0, -4.0, 0.0, -2147483648.0]), ([4, -4i32 as u32, 0, 0x8000_0000], 0));
        // cvtdq2ps xmm1, xmm2: 16,777,217 is not a single.
        let (c, _) = checked(&[0x0f, 0x5b, 0xca, 0x0f, 0x05], &[], &|c| (c.xmm[4], c.xmm[5]) = (16777217 | (-1i32 as u32 as u64) << 32, i32::MIN as u32 as u64));
        assert_eq!((c.xmm[2], c.xmm[3], c.mxcsr & 0x3f), (16777216.0f32.to_bits() as u64 | ((-1.0f32).to_bits() as u64) << 32, (-2147483648.0f32).to_bits() as u64, 0x20));
        // vcvttps2dq ymm1, ymm2: the upper half as the lower, and marked.
        let (c, _) = checked(&[&vex3(1, 2, true, 0x5b, 1, 0, Ok(2))[..], &[0x0f, 0x05]].concat(), &[], &|c| {
            let two = |a: f32, b: f32| a.to_bits() as u64 | (b.to_bits() as u64) << 32;
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (two(1.5, -1.5), two(100.0, 3e9), two(f32::NAN, 9.99), two(-3e9, -8.0));
        });
        assert_eq!((c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]), (1 | 0xffff_ffff << 32, 100 | 0x8000_0000 << 32, 0x8000_0000 | 9 << 32, 0x8000_0000 | 0xffff_fff8 << 32));
        assert_eq!((c.in_use, c.mxcsr & 0x3f), (6, 0x21));

        // VSHUFPD of 256 bits by all sixteen of its byte's four bits (and the four
        // above them, which it does not read) and VSHUFPS by bytes of every
        // kind, in every overlap of registers and from memory. An Ivy Bridge's.
        let mut forms = Vec::new();
        let overlaps = [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(5)), (1, 1, Err(8))];
        for by in (0..16u8).chain([0xf0, 0xa5]) {
            for (reg, v, rm) in overlaps {
                forms.push([&vex3(1, 1, true, 0xc6, reg, v, rm)[..], &[by]].concat());
            }
        }
        for by in [0x00u8, 0x1b, 0xe4, 0x4e, 0xdd, 0x88, 0xff, 0x93, 0x27, 0x72] {
            for (reg, v, rm) in overlaps {
                forms.push([&vex3(1, 0, true, 0xc6, reg, v, rm)[..], &[by]].concat());
            }
        }
        let (code, programs) = gather(forms);
        let data: Vec<u8> = (0..64u64).map(|i| (telling(i / 8 + 300) >> (8 * (i % 8))) as u8).collect();
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            for seed in [1u64, 77] {
                run(&code, &programs, &data, &|c| {
                    c.reg[RSI] = DATA;
                    for i in 0..32 {
                        (c.xmm[i], c.ymm[i]) = (telling(i as u64 + seed), telling(i as u64 + seed + 100));
                    }
                });
            }
        }
        // Said outright: vshufpd ymm1, ymm2, ymm3, 0101b has the first's low, the
        // operand's low, the first's upper's high, the operand's upper's low;
        // vshufps ymm1, ymm2, ymm3, 4Eh has in each half the first's upper two
        // and the operand's lower two.
        let regs = |c: &mut Cpu| {
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (0x11, 0x22, 0x33, 0x44);
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (0xaa, 0xbb, 0xcc, 0xdd);
        };
        let (c, _) = checked(&[&vex3(1, 1, true, 0xc6, 1, 2, Ok(3))[..], &[0b0101, 0x0f, 0x05]].concat(), &[], &regs);
        assert_eq!((c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.in_use), (0x22, 0xaa, 0x44, 0xcc, 6));
        let regs = |c: &mut Cpu| {
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (0x2_0000_0001, 0x4_0000_0003, 0x6_0000_0005, 0x8_0000_0007);
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (0xb_0000_000a, 0xd_0000_000c, 0xf_0000_000e, 0x11_0000_0010);
        };
        let (c, _) = checked(&[&vex3(1, 0, true, 0xc6, 1, 2, Ok(3))[..], &[0x4e, 0x0f, 0x05]].concat(), &[], &regs);
        assert_eq!((c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.in_use), (0x4_0000_0003, 0xb_0000_000a, 0x8_0000_0007, 0xf_0000_000e, 6));

        // The roundings that say (R282's): roundpd xmm1, xmm2 down, up and cut
        // off, of a number that is whole and one that is not: not exact is said
        // of the second alone; and roundss of what is not whole.
        let rounded = |code: &[u8], from: [f64; 2]| {
            let (c, _) = checked(&[code, &[0x0f, 0x05]].concat(), &[], &|c| (c.xmm[2], c.xmm[3], c.xmm[4], c.xmm[5]) = (9, 9, from[0].to_bits(), from[1].to_bits()));
            ([f64::from_bits(c.xmm[2]), f64::from_bits(c.xmm[3])], c.mxcsr & 0x3f)
        };
        assert_eq!(rounded(&[0x66, 0x0f, 0x3a, 0x09, 0xca, 1], [-1.5, 2.5]), ([-2.0, 2.0], 0x20));
        assert_eq!(rounded(&[0x66, 0x0f, 0x3a, 0x09, 0xca, 2], [-1.5, 2.5]), ([-1.0, 3.0], 0x20));
        assert_eq!(rounded(&[0x66, 0x0f, 0x3a, 0x09, 0xca, 3], [-1.5, 2.5]), ([-1.0, 2.0], 0x20));
        assert_eq!(rounded(&[0x66, 0x0f, 0x3a, 0x09, 0xca, 0], [-1.5, 2.5]), ([-2.0, 2.0], 0x20));
        for way in 0..4 {
            assert_eq!(rounded(&[0x66, 0x0f, 0x3a, 0x09, 0xca, way], [-7.0, 1e300]), ([-7.0, 1e300], 0), "{way}");
            assert_eq!(rounded(&[0x66, 0x0f, 0x3a, 0x09, 0xca, way | 8], [-7.5, 1e300]).1, 0, "{way}");
            assert_eq!(rounded(&[0x66, 0x0f, 0x3a, 0x0b, 0xca, way], [0.25, 1e300]).1, 0x20, "{way}");
            assert_eq!(rounded(&[0x66, 0x0f, 0x3a, 0x0b, 0xca, way], [4.0, 0.25]).1, 0, "{way}");
        }
        let (c, _) = checked(&[0x66, 0x0f, 0x3a, 0x0a, 0xca, 1, 0x0f, 0x05], &[], &|c| (c.xmm[2], c.xmm[4]) = (0x5555_5555_0000_0000, (-0.5f32).to_bits() as u64));
        assert_eq!((c.xmm[2], c.mxcsr & 0x3f), (0x5555_5555_0000_0000 | (-1.0f32).to_bits() as u64, 0x20));

        // What begins no block: the opcode with F2h (none of SSE's), and behind
        // VEX with a first source named; the shuffles of 256 bits with F3h or F2h.
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            assert!(begun(&[0x0f, 0x5b, 0xca]) && begun(&[0x66, 0x0f, 0x5b, 0xca]) && begun(&[0xf3, 0x0f, 0x5b, 0xca]) && !begun(&[0xf2, 0x0f, 0x5b, 0xca]));
            for long in [false, true] {
                for pp in 0..3 {
                    assert!(begun(&vex3(1, pp, long, 0x5b, 1, 0, Ok(2))) && !begun(&vex3(1, pp, long, 0x5b, 1, 2, Ok(3))), "{pp} {long}");
                }
                assert!(!begun(&vex3(1, 3, long, 0x5b, 1, 0, Ok(2))));
                for pp in 0..4 {
                    assert_eq!(begun(&[&vex3(1, pp, long, 0xc6, 1, 2, Ok(3))[..], &[1]].concat()), pp < 2, "{pp} {long}");
                }
            }
        }
        // Each at memory the guest has not: the fault is the guest's at the
        // instruction, nothing changed. And the sixteen and the 32 bytes that end
        // what is mapped are read (a host's page is 16,384 bytes).
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let shuffle = [&vex3(1, 1, true, 0xc6, 1, 2, Err(0))[..], &[5]].concat();
        for one in [vec![0xf3, 0x0f, 0x5b, 0x0e], vec![0x66, 0x0f, 0x5b, 0x0e], vec![0x0f, 0x5b, 0x0e], vex3(1, 1, false, 0x5b, 1, 0, Err(0)), vex3(1, 2, true, 0x5b, 1, 0, Err(0)), vex3(1, 0, true, 0x5b, 1, 0, Err(0)), shuffle.clone()] {
            let code = [&one[..], &[0x0f, 0x05]].concat();
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = DATA + 16384;
                (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]) = (1, 2, 3, 4, 5, 6);
                let before = c.mxcsr;
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(c.reg[RSI], Access::Read)), "{one:02x?}");
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4], c.mxcsr), (CODE, 1, 2, 3, 4, 5, 6, before), "{one:02x?}");
            }
            let long = one[0] == 0xc4 && one[2] & 4 != 0 || one[0] == 0xc5 && one[1] & 4 != 0;
            let size = if long { 32 } else { 16 };
            let mut m = guest(&code, &[]);
            m.map(SHUT, 16384, R | W).unwrap();
            m.write_bytes(SHUT + 16384 - size, &bytes(3, one == [0x0f, 0x5b, 0x0e] || one == vex3(1, 0, true, 0x5b, 1, 0, Err(0)))[..size as usize]).unwrap();
            let mut jit = Jit::new(true, 1).unwrap();
            both(&mut jit, &mut m, CODE, &|c| {
                fill(c, 4, false);
                c.reg[RSI] = SHUT + 16384 - size;
            });
            assert_eq!((jit.stats.checked, jit.stats.faults), (1, 0), "{one:02x?}");
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn counts_of_zeros_as_a_haswell() {
        // TZCNT and LZCNT (R240) of EBX and RBX into EAX and RAX, of a register into
        // itself, of memory; each under every condition. The thread is a Haswell.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let list: &[&[u8]] = &[
            &[0xf3, 0x0f, 0xbc, 0xc3],
            &[0xf3, 0x0f, 0xbd, 0xc3],
            &[0xf3, 0x48, 0x0f, 0xbc, 0xc3],
            &[0xf3, 0x48, 0x0f, 0xbd, 0xc3],
            &[0xf3, 0x0f, 0xbc, 0xdb],
            &[0xf3, 0x48, 0x0f, 0xbd, 0xdb],
            &[0xf3, 0x0f, 0xbc, 0x06],
            &[0xf3, 0x48, 0x0f, 0xbd, 0x06],
            &[0xf3, 0x48, 0x0f, 0xbc, 0x06],
            &[0xf3, 0x0f, 0xbd, 0x06],
        ];
        for value in [0u64, 1, 2, 0x80, 0x8000_0000, 0x1_0000_0000, 1 << 63, 0xffff_0000_0000_0000, 0x7fff_ffff, 0x4000_0000_0000_0000, u64::MAX] {
            under_every_condition(list, &value.to_le_bytes(), &|c| {
                c.reg[RAX] = 0x1122_3344_5566_7788;
                c.reg[RBX] = value;
                c.reg[RSI] = DATA;
            });
            // What they count: the interpreter's answer is the machine's (R233).
            let (c, _) = checked(&[0xf3, 0x48, 0x0f, 0xbc, 0xc3, 0xf3, 0x48, 0x0f, 0xbd, 0xd3, 0x0f, 0x05], &[], &|c| c.reg[RBX] = value);
            assert_eq!((c.reg[RAX], c.reg[2]), (if value == 0 { 64 } else { value.trailing_zeros() as u64 }, value.leading_zeros() as u64));
        }
    }

    /// VEX of three bytes before an instruction of general registers (R247): `reg`
    /// in ModRM's field, `v` in vvvv, the operand a register or `[rsi + disp8]`.
    fn vexg(map: u8, pp: u8, wide: bool, op: u8, reg: u8, v: u8, rm: Result<u8, u8>) -> Vec<u8> {
        let (b, modrm) = match rm {
            Ok(r) => (r >> 3, 0xc0 | (reg & 7) << 3 | r & 7),
            Err(_) => (0, 0x46 | (reg & 7) << 3),
        };
        let mut code = vec![0xc4, (!reg >> 3 & 1) << 7 | 0x40 | (!b & 1) << 5 | map, (wide as u8) << 7 | (!v & 15) << 3 | pp, op, modrm];
        code.extend(rm.err());
        code
    }

    #[test]
    fn bmi_as_a_haswell() {
        // R247. ANDN, BLSR, BLSMSK, BLSI, BZHI, MULX, BEXTR, SHLX, SARX, SHRX and
        // RORX, at 32 and 64 bits: of three registers, with two or all of them one,
        // of the upper eight, and with the operand in memory; each under every
        // condition, from flags all set and all clear, held to the interpreter.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        // CF, PF, AF, ZF, SF and OF.
        const SIX: u64 = 0x8d5;
        // (the map, pp, the opcode, ModRM's field if it is not a register)
        let kinds: [(u8, u8, u8, Option<u8>); 10] = [
            (2, 0, 0xf2, None),
            (2, 0, 0xf3, Some(1)),
            (2, 0, 0xf3, Some(2)),
            (2, 0, 0xf3, Some(3)),
            (2, 0, 0xf5, None),
            (2, 3, 0xf6, None),
            (2, 0, 0xf7, None),
            (2, 1, 0xf7, None),
            (2, 2, 0xf7, None),
            (2, 3, 0xf7, None),
        ];
        let mut list: Vec<Vec<u8>> = Vec::new();
        for wide in [false, true] {
            for (map, pp, op, field) in kinds {
                // (ModRM's register, vvvv's, the operand's)
                for (reg, v, rm) in [(0, 3, Ok(1)), (3, 3, Ok(3)), (0, 0, Ok(1)), (0, 3, Ok(0)), (1, 3, Ok(1)), (9, 10, Ok(11)), (0, 3, Err(8)), (3, 3, Err(8))] {
                    list.push(vexg(map, pp, wide, op, field.unwrap_or(reg), v, rm));
                }
            }
            for by in [0u8, 1, 31, 32, 63, 0x85] {
                for (reg, rm) in [(0, Ok(1)), (1, Ok(1)), (9, Ok(11)), (0, Err(8))] {
                    let mut code = vexg(3, 3, wide, 0xf0, reg, 0, rm);
                    code.push(by);
                    list.push(code);
                }
            }
        }
        let list: Vec<&[u8]> = list.iter().map(|c| &c[..]).collect();
        let operands = [0u64, 1, 0x8000_0000, 0xffff_ffff, 1 << 63, u64::MAX, 0x1234_5678_9abc_def0, 0x8000_0000_8000_0001];
        // What BZHI's index, BEXTR's start and length, and the shifts' counts are
        // read from: on each side of 32 and of 64, and with something above the
        // byte that is read.
        let controls = [0u64, 1, 31, 32, 33, 63, 64, 65, 0xff, 0x0105, 0x0800, 0x0804, 0x2000, 0x4004, 0x2020, 0x4040, 0xff3f, 0x1_0000_1f01];
        for (i, &control) in controls.iter().enumerate() {
            let operand = operands[i % operands.len()];
            let other = operands[(i + 3) % operands.len()];
            let mut data = [0u8; 16];
            data[8..].copy_from_slice(&operand.to_le_bytes());
            under_every_condition(&list, &data, &|c| {
                c.rflags = if i % 2 == 0 { c.rflags | SIX } else { c.rflags & !SIX };
                (c.reg[RAX], c.reg[1], c.reg[2], c.reg[RBX]) = (other, operand, other.rotate_left(7) | 3, control);
                (c.reg[9], c.reg[10], c.reg[11]) = (0x1122_3344_5566_7788, control, operand);
                c.reg[RSI] = DATA;
            });
        }
        for &operand in &operands {
            for &other in &operands {
                let mut data = [0u8; 16];
                data[8..].copy_from_slice(&operand.to_le_bytes());
                under_every_condition(&list, &data, &|c| {
                    (c.reg[RAX], c.reg[1], c.reg[2], c.reg[RBX]) = (other, operand, other, other);
                    (c.reg[9], c.reg[10], c.reg[11]) = (other, other, operand);
                    c.reg[RSI] = DATA;
                });
            }
        }
        // What they give: andn rax, rbx, rcx; bzhi edx, ecx, ebx; shlx r9, rcx, rbx;
        // mulx r8, r10, rcx (RDX times RCX).
        let mut code = vexg(2, 0, true, 0xf2, 0, 3, Ok(1));
        code.extend(vexg(2, 1, true, 0xf7, 9, 3, Ok(1)));
        code.extend(vexg(2, 3, true, 0xf6, 8, 10, Ok(1)));
        code.extend(vexg(2, 0, false, 0xf5, 2, 3, Ok(1)));
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| (c.reg[1], c.reg[2], c.reg[RBX]) = (0xffff_0000_ffff_00ff, 1 << 62, 0x0c));
        assert_eq!((c.reg[RAX], c.reg[9]), (0xffff_0000_ffff_00f3, 0xf_0000_ffff_00ff_000));
        assert_eq!((c.reg[10], c.reg[8], c.reg[2]), (0xc000_0000_0000_0000, 0x3fff_c000_3fff_c03f, 0xff));
    }

    #[test]
    fn bmi_that_is_not_translated() {
        // R247. With RSP as a register, PEXT and PDEP, with L set, and all of them
        // to an Ivy Bridge: read by the interpreter, no block begun at them.
        use crate::jit::translate::translate;
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let andn = vexg(2, 0, true, 0xf2, 0, 3, Ok(1));
        assert!(begun(&andn));
        for code in [
            vexg(2, 0, true, 0xf2, 4, 3, Ok(1)),
            vexg(2, 0, true, 0xf2, 0, 4, Ok(1)),
            vexg(2, 0, true, 0xf2, 0, 3, Ok(4)),
            vexg(2, 0, true, 0xf3, 1, 4, Ok(1)),
            vexg(2, 0, true, 0xf3, 0, 3, Ok(1)),
            vexg(2, 0, true, 0xf3, 4, 3, Ok(1)),
            vexg(2, 2, true, 0xf5, 0, 3, Ok(1)),
            vexg(2, 3, true, 0xf5, 0, 3, Ok(1)),
            vexg(2, 1, true, 0xf2, 0, 3, Ok(1)),
            vexg(2, 0, true, 0xf6, 0, 3, Ok(1)),
            [vexg(3, 3, true, 0xf0, 0, 3, Ok(1)), vec![5]].concat(),
        ] {
            assert!(!begun(&code), "{code:02x?}");
        }
        let mut long = andn.clone();
        long[2] |= 4;
        assert!(!begun(&long));
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        assert!(!begun(&andn));
    }

    #[test]
    fn bmi_whose_operand_faults_has_done_nothing() {
        // R247. Each that reads memory, at memory neither the guest nor the host
        // has: the fault is the guest's at the instruction, the registers and the
        // flags as they were.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        const SIX: u64 = 0x8d5;
        let at = DATA + 16384;
        let mut cases: Vec<Vec<u8>> = Vec::new();
        for (pp, op, reg) in [(0, 0xf2, 0), (0, 0xf3, 1), (0, 0xf3, 3), (0, 0xf5, 0), (3, 0xf6, 0), (0, 0xf7, 0), (1, 0xf7, 0)] {
            cases.push(vexg(2, pp, true, op, reg, 3, Err(0)));
        }
        cases.push([vexg(3, 3, false, 0xf0, 0, 0, Err(0)), vec![9]].concat());
        for mut code in cases {
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                (c.reg[RAX], c.reg[2], c.reg[RBX], c.reg[RSI]) = (1, 2, 3, at);
                let flags = c.rflags | SIX;
                c.rflags = flags;
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(at, Access::Read)), "{code:02x?}");
                crate::cpu::settle(&mut c);
                assert_eq!((c.rip, c.reg[RAX], c.reg[2], c.reg[RBX], c.rflags), (CODE, 1, 2, 3, flags), "{code:02x?}");
                assert_eq!(jit.stats.faults, 1, "{code:02x?}: the block ran into it");
            }
        }
    }

    #[test]
    fn fma_of_one_number_as_a_haswell() {
        // R248. The twelve, of doubles and of singles: of three registers, with two
        // or all of them one, of the upper eight, and with the operand in memory;
        // over numbers that round, cancel, overflow, are denormal, zero, infinite
        // and not numbers. Held to the interpreter (the registers whole, MXCSR).
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let fma = |op: u8, double: bool, reg: u8, v: u8, rm: Result<u8, u8>| {
            let mut code = vexg(2, 1, double, op, reg, v, rm);
            code.extend([0x0f, 0x05]);
            code
        };
        let doubles: [f64; 18] = [
            0.0, -0.0, 1.0, -1.0, 1.5, 1.0 + f64::EPSILON, 0.1, 3.0, 1e308, -1e308, 5e-324, 2.0 * f64::MIN_POSITIVE, 1e-200, 1e200,
            f64::INFINITY, f64::NEG_INFINITY, f64::NAN, f64::from_bits(0x7ff0_0000_0000_0001),
        ];
        let singles: [f32; 18] = [
            0.0, -0.0, 1.0, -1.0, 1.5, 1.0 + f32::EPSILON, 0.1, 3.0, 3e38, -3e38, 1e-45, 2.0 * f32::MIN_POSITIVE, 1e-30, 1e30,
            f32::INFINITY, f32::NEG_INFINITY, f32::NAN, f32::from_bits(0x7f80_0001),
        ];
        // (Not the smallest normal number itself: a result that rounds up to it is
        // "too small" to the host, which says so before rounding, and not to x86,
        // which says so after. Blocks have the host's there, in MXCSR's flag for
        // it alone, with all their arithmetic: R116's "not done".)
        // What is above a single in its half of the register, which stays.
        let above = 0x5a5a_a5a5u64 << 32;
        let word = |double: bool, i: usize| if double { doubles[i].to_bits() } else { above | singles[i].to_bits() as u64 };
        let run = |ops: &[u8], forms: &[(u8, u8, Result<u8, u8>)], values: &[usize]| {
            for double in [true, false] {
                let mut code = Vec::new();
                let mut programs = Vec::new();
                for &op in ops {
                    for &(reg, v, rm) in forms {
                        programs.push(CODE + code.len() as u64);
                        code.extend(fma(op, double, reg, v, rm));
                    }
                }
                for check in [true, false] {
                    let mut m = guest(&code, &[0; 16]);
                    let mut jit = Jit::new(check, 1).unwrap();
                    for &a in values {
                        for &b in values {
                            for &c in values {
                                m.write_bytes(DATA + 8, &word(double, c).to_le_bytes()).unwrap();
                                for &rip in &programs {
                                    both(&mut jit, &mut m, rip, &|cpu| {
                                        for (r, i) in [(1, a), (2, b), (3, c), (9, a), (10, b), (11, c)] {
                                            (cpu.xmm[2 * r], cpu.xmm[2 * r + 1]) = (word(double, i), 0x1111_2222_3333_4444 * r as u64);
                                            (cpu.ymm[2 * r], cpu.ymm[2 * r + 1]) = (7, 8);
                                        }
                                        cpu.reg[RSI] = DATA;
                                    });
                                }
                            }
                        }
                    }
                    assert!(jit.stats.entered as usize >= programs.len());
                }
            }
        };
        let ops: Vec<u8> = [0x90u8, 0xa0, 0xb0].iter().flat_map(|h| [9u8, 0xb, 0xd, 0xf].map(|l| h | l)).collect();
        let forms = [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(8)), (1, 1, Err(8))];
        // Every one of them every way, over nine numbers; then each kind over all.
        run(&ops, &forms, &[0, 2, 3, 5, 6, 8, 10, 14, 16]);
        run(&[0xa9, 0xab, 0xad, 0xaf], &[(1, 2, Ok(3)), (1, 2, Err(8))], &(0..18).collect::<Vec<_>>());
        // What they give: vfmadd213sd xmm1, xmm2, xmm3 rounds once (the product of
        // two numbers just above one, less that product rounded, is the bit the
        // rounding lost and not nothing), and
        // vfnmadd231sd xmm9, xmm10, xmm11 is the first less the product.
        let near = 1.0 + f64::EPSILON;
        let mut code = vexg(2, 1, true, 0xa9, 1, 2, Ok(3));
        code.extend(vexg(2, 1, true, 0xbd, 9, 10, Ok(11)));
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[2], c.xmm[4], c.xmm[6]) = (near.to_bits(), near.to_bits(), (-(near * near)).to_bits());
            (c.xmm[18], c.xmm[20], c.xmm[22]) = (10.0f64.to_bits(), 3.0f64.to_bits(), 2.5f64.to_bits());
        });
        assert_eq!(f64::from_bits(c.xmm[2]), f64::EPSILON * f64::EPSILON);
        assert_eq!(f64::from_bits(c.xmm[18]), 2.5);
    }

    #[test]
    fn fma_that_is_not_translated_and_one_that_faults() {
        // R248. Those with L set, and all of them to an Ivy Bridge, begin no
        // block. (The packed ones do since R258, which has their tests.) One
        // whose operand is memory neither the guest
        // nor the host has: the fault is the guest's at the instruction, the
        // registers as they were.
        use crate::jit::translate::translate;
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let one = vexg(2, 1, true, 0xa9, 1, 2, Ok(3));
        assert!(begun(&one));
        let mut long = one.clone();
        long[2] |= 4;
        assert!(!begun(&long));
        let at = DATA + 16384;
        for double in [true, false] {
            let mut code = vexg(2, 1, double, 0x99, 1, 2, Err(0));
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = at;
                (c.xmm[2], c.xmm[3], c.xmm[4], c.ymm[2]) = (1, 2, 3, 4);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(at, Access::Read)));
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.xmm[4], c.ymm[2]), (CODE, 1, 2, 3, 4));
                assert_eq!(jit.stats.faults, 1, "the block ran into it");
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        assert!(!begun(&one));
    }

    #[test]
    fn mxcsr_stored_by_a_block() {
        // R249. STMXCSR and VSTMXCSR, to [rsi+8] and below RSP: after nothing; after
        // arithmetic in the same block that is not exact and that divides by zero;
        // and with a flag in MXCSR before. Held to the interpreter, memory too.
        let programs: [&[u8]; 5] = [
            // stmxcsr [rsi+8]
            &[0x0f, 0xae, 0x5e, 0x08, 0x0f, 0x05],
            // vstmxcsr [rsi+8]
            &[0xc5, 0xf8, 0xae, 0x5e, 0x08, 0x0f, 0x05],
            // divsd xmm1, xmm2; stmxcsr [rsi+8]
            &[0xf2, 0x0f, 0x5e, 0xca, 0x0f, 0xae, 0x5e, 0x08, 0x0f, 0x05],
            // divsd xmm1, xmm2; divsd xmm3, xmm4; vstmxcsr [rsi+8]; addsd xmm1, xmm3
            &[0xf2, 0x0f, 0x5e, 0xca, 0xf2, 0x0f, 0x5e, 0xdc, 0xc5, 0xf8, 0xae, 0x5e, 0x08, 0xf2, 0x0f, 0x58, 0xcb, 0x0f, 0x05],
            // divsd xmm3, xmm4; stmxcsr [rsp-16]; mov eax, [rsp-16]
            &[0xf2, 0x0f, 0x5e, 0xdc, 0x0f, 0xae, 0x5c, 0x24, 0xf0, 0x8b, 0x44, 0x24, 0xf0, 0x0f, 0x05],
        ];
        let set = |before: u32| {
            move |c: &mut Cpu| {
                (c.xmm[2], c.xmm[4], c.xmm[6], c.xmm[8]) = (1.0f64.to_bits(), 3.0f64.to_bits(), 1.0f64.to_bits(), 0);
                c.reg[RSI] = DATA;
                c.mxcsr = before;
            }
        };
        for before in [0x1f80, 0x1f81, 0x1fa0] {
            for code in programs {
                checked(code, &[0x55; 32], &set(before));
            }
        }
        // Said outright: one third is not exact (20h), one by nothing is a division
        // by zero (4), and the store has both with what was there.
        let (c, m) = checked(programs[3], &[0x55; 32], &set(0x1f81));
        let mut stored = [0; 8];
        m.read_bytes(DATA + 8, &mut stored).unwrap();
        assert_eq!(stored, [0xa5, 0x1f, 0, 0, 0x55, 0x55, 0x55, 0x55]);
        assert_eq!(c.mxcsr, 0x1fa5);
        let (c, _) = checked(programs[4], &[], &set(0x1f80));
        assert_eq!(c.reg[RAX], 0x1f84);
    }

    #[test]
    fn comparisons_of_one_number() {
        // R249. CMPSS and CMPSD and behind VEX, the eight comparisons: of registers
        // every way they can be one, of the upper eight, and with the operand in
        // memory; over numbers, zeros of both signs, infinities, a denormal, and
        // quiet and signalling "not a number". Held to the interpreter (the
        // registers whole, MXCSR).
        let doubles = [0.0, -0.0, 1.0, -1.0, 1.5, 5e-324, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, f64::from_bits(0x7ff0_0000_0000_0001)];
        let singles = [0.0, -0.0, 1.0, -1.0, 1.5, 1e-45, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, f32::from_bits(0x7f80_0001)];
        let above = 0x5a5a_a5a5u64 << 32;
        let word = |double: bool, i: usize| if double { doubles[i].to_bits() } else { above | singles[i].to_bits() as u64 };
        for double in [true, false] {
            let mut code = Vec::new();
            let mut programs = Vec::new();
            for which in 0..8u8 {
                // cmpsd xmm1, xmm2; xmm1, xmm1; xmm9, xmm10; xmm1, [rsi+8]
                let legacy: [&[u8]; 4] = [&[0x0f, 0xc2, 0xca], &[0x0f, 0xc2, 0xc9], &[0x45, 0x0f, 0xc2, 0xca], &[0x0f, 0xc2, 0x4e, 0x08]];
                for form in legacy {
                    programs.push(CODE + code.len() as u64);
                    code.push(if double { 0xf2 } else { 0xf3 });
                    code.extend(form);
                    code.extend([which, 0x0f, 0x05]);
                }
                for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(8))] {
                    programs.push(CODE + code.len() as u64);
                    code.extend(vexg(1, if double { 3 } else { 2 }, false, 0xc2, reg, v, rm));
                    code.extend([which, 0x0f, 0x05]);
                }
            }
            for check in [true, false] {
                let mut m = guest(&code, &[0; 16]);
                let mut jit = Jit::new(check, 1).unwrap();
                for a in 0..doubles.len() {
                    for b in 0..doubles.len() {
                        m.write_bytes(DATA + 8, &word(double, b).to_le_bytes()).unwrap();
                        for &rip in &programs {
                            both(&mut jit, &mut m, rip, &|cpu| {
                                for (r, i) in [(1, a), (2, b), (3, b), (9, a), (10, b), (11, a)] {
                                    (cpu.xmm[2 * r], cpu.xmm[2 * r + 1]) = (word(double, i), 0x1111_2222_3333_4444 * r as u64);
                                    (cpu.ymm[2 * r], cpu.ymm[2 * r + 1]) = (7, 8);
                                }
                                cpu.reg[RSI] = DATA;
                            });
                        }
                    }
                }
                assert!(jit.stats.entered as usize >= programs.len());
            }
        }
        // Said outright: cmpltsd xmm1, xmm2 of one and two is all ones below what
        // was above; cmpnlesd xmm3, xmm4 of a number and what is not one is yes;
        // vcmpeqss xmm5, xmm6, xmm7 of two that differ is nothing, with xmm6's rest.
        let code = [0xf2, 0x0f, 0xc2, 0xca, 1, 0xf2, 0x0f, 0xc2, 0xdc, 6, 0xc5, 0xca, 0xc2, 0xef, 0, 0x0f, 0x05];
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[2], c.xmm[3], c.xmm[4]) = (1.0f64.to_bits(), 77, 2.0f64.to_bits());
            (c.xmm[6], c.xmm[8]) = (1.0f64.to_bits(), f64::NAN.to_bits());
            (c.xmm[12], c.xmm[13], c.xmm[14]) = (0x99_3f80_0000, 88, 0x4000_0000);
            c.ymm[10] = 5;
        });
        assert_eq!((c.xmm[2], c.xmm[3]), (u64::MAX, 77));
        assert_eq!(c.xmm[6], u64::MAX);
        assert_eq!((c.xmm[10], c.xmm[11], c.ymm[10]), (0x99_0000_0000, 88, 0));
    }

    #[test]
    fn blends_by_a_register() {
        // R249. BLENDVPS, BLENDVPD and PBLENDVB, which choose by XMM0, and the three
        // behind VEX, which name the register that chooses: of registers every way
        // they can be one (the one that chooses too), of the upper eight, and with
        // the operand in memory. Held to the interpreter.
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for op in [0x10u8, 0x14, 0x15] {
            // xmm1, xmm2; xmm1, xmm1; xmm0, xmm2; xmm1, xmm0; xmm9, xmm10;
            // xmm1, [rsi+16]
            let forms: [&[u8]; 6] = [&[0xca], &[0xc9], &[0xc2], &[0xc8], &[0xca], &[0x4e, 0x10]];
            for (i, form) in forms.into_iter().enumerate() {
                programs.push(CODE + code.len() as u64);
                code.push(0x66);
                if i == 4 {
                    code.push(0x45);
                }
                code.extend([0x0f, 0x38, op]);
                code.extend(form);
                code.extend([0x0f, 0x05]);
            }
        }
        for op in [0x4au8, 0x4b, 0x4c] {
            for (reg, v, rm, by) in
                [(1, 2, Ok(3), 4u8), (1, 1, Ok(3), 4), (1, 2, Ok(1), 4), (1, 2, Ok(3), 1), (1, 2, Ok(3), 2), (1, 2, Ok(3), 3), (1, 1, Ok(1), 1), (9, 10, Ok(11), 12), (1, 2, Err(1), 4)]
            {
                programs.push(CODE + code.len() as u64);
                code.extend(vexg(3, 1, false, op, reg, v, rm));
                code.extend([by << 4, 0x0f, 0x05]);
            }
        }
        let mix = |r: u64, k: u64| (r + 1).wrapping_mul(k).rotate_left(r as u32 * 5);
        let data: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(37) ^ 0x5a).collect();
        for check in [true, false] {
            let mut m = guest(&code, &data);
            let mut jit = Jit::new(check, 1).unwrap();
            for turn in 0..4u64 {
                for &rip in &programs {
                    both(&mut jit, &mut m, rip, &|cpu| {
                        for r in 0..16 {
                            (cpu.xmm[2 * r], cpu.xmm[2 * r + 1]) = (mix(r as u64 + 16 * turn, 0x9e37_79b9_7f4a_7c15), mix(r as u64 + 16 * turn, 0xc2b2_ae3d_27d4_eb4f));
                            (cpu.ymm[2 * r], cpu.ymm[2 * r + 1]) = (7, 8);
                        }
                        cpu.reg[RSI] = DATA;
                    });
                }
            }
            assert!(jit.stats.entered as usize >= programs.len());
        }
        // Said outright: vblendvpd xmm1, xmm2, xmm3, xmm4 with the sign of xmm4's
        // low element set and its high one's clear is xmm3's low and xmm2's high,
        // and nothing above; pblendvb xmm5, xmm6 chooses by XMM0's bytes.
        let code = [0xc4, 0xe3, 0x69, 0x4b, 0xcb, 0x40, 0x66, 0x0f, 0x38, 0x10, 0xee, 0x0f, 0x05];
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[4], c.xmm[5], c.xmm[6], c.xmm[7]) = (1, 2, 3, 4);
            (c.xmm[8], c.xmm[9], c.ymm[2]) = (1 << 63, u64::MAX >> 1, 9);
            (c.xmm[0], c.xmm[1]) = (0x80_00_7f_ff_80_01_00_80, 0);
            (c.xmm[10], c.xmm[11], c.xmm[12], c.xmm[13]) = (0x1111_1111_1111_1111, 5, 0x2222_2222_2222_2222, 6);
        });
        assert_eq!((c.xmm[2], c.xmm[3], c.ymm[2]), (3, 2, 0));
        assert_eq!((c.xmm[10], c.xmm[11]), (0x22_11_11_22_22_11_11_22, 5));
    }

    #[test]
    fn packed_arithmetic_of_floats() {
        // R255. ADD, MUL, SUB, MIN, DIV, MAX and SQRT of two doubles and of four
        // singles, and the eight packed comparisons, legacy and behind VEX: of
        // registers every way they can be one, of the upper eight, and with the
        // operand in memory; over numbers, zeros of both signs, what overflows and
        // what underflows, a denormal, the smallest normal, infinities, and quiet
        // and signalling "not a number", in each element. Held to the interpreter
        // (the registers whole, MXCSR).
        let doubles = [0.0, -0.0, 1.0, -1.0, 1.5, 0.1, 3.0, 1e308, -1e308, 1e-200, 5e-324, f64::MIN_POSITIVE, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, f64::from_bits(0x7ff0_0000_0000_0001)];
        let singles = [0.0, -0.0, 1.0, -1.0, 1.5, 0.1, 3.0, 3e38, -3e38, 1e-30, 1e-45, f32::MIN_POSITIVE, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, f32::from_bits(0x7f80_0001)];
        let n = doubles.len();
        // A register's two halves for the pair of values `i` and `j`.
        let halves = |double: bool, i: usize, j: usize| -> (u64, u64) {
            if double {
                (doubles[i].to_bits(), doubles[j].to_bits())
            } else {
                let s = |k: usize| singles[k % n].to_bits() as u64;
                (s(i) | s(j) << 32, s(i + j + 5) | s(i * 3 + j + 1) << 32)
            }
        };
        for double in [true, false] {
            let mut code = Vec::new();
            let mut programs = Vec::new();
            let ops = [0x58u8, 0x59, 0x5c, 0x5d, 0x5e, 0x5f, 0x51].into_iter().map(|op| (op, None)).chain((0..8u8).map(|which| (0xc2, Some(which))));
            for (op, which) in ops {
                // addpd xmm1, xmm2; xmm1, xmm1; xmm9, xmm10; xmm1, [rsi+16]
                let legacy: [&[u8]; 4] = [&[0x0f, op, 0xca], &[0x0f, op, 0xc9], &[0x45, 0x0f, op, 0xca], &[0x0f, op, 0x4e, 0x10]];
                for form in legacy {
                    programs.push(CODE + code.len() as u64);
                    if double {
                        code.push(0x66);
                    }
                    code.extend(form);
                    code.extend(which);
                    code.extend([0x0f, 0x05]);
                }
                for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(8))] {
                    programs.push(CODE + code.len() as u64);
                    // (The square root has no first source.)
                    code.extend(vexg(1, double as u8, false, op, reg, if op == 0x51 { 0 } else { v }, rm));
                    code.extend(which);
                    code.extend([0x0f, 0x05]);
                }
            }
            for check in [true, false] {
                let mut m = guest(&code, &[0; 64]);
                let mut jit = Jit::new(check, 1).unwrap();
                for a in 0..n {
                    for b in 0..n {
                        let (x, y) = (halves(double, a, (a + b + 1) % n), halves(double, b, (2 * a + b + 3) % n));
                        for at in [8, 16] {
                            m.write_bytes(DATA + at, &y.0.to_le_bytes()).unwrap();
                            m.write_bytes(DATA + at + 8, &y.1.to_le_bytes()).unwrap();
                        }
                        for &rip in &programs {
                            both(&mut jit, &mut m, rip, &|cpu| {
                                for (r, value) in [(1, x), (2, y), (3, y), (9, x), (10, y), (11, x)] {
                                    (cpu.xmm[2 * r], cpu.xmm[2 * r + 1]) = value;
                                    (cpu.ymm[2 * r], cpu.ymm[2 * r + 1]) = (7, 8);
                                }
                                cpu.reg[RSI] = DATA;
                            });
                        }
                    }
                }
                assert!(jit.stats.entered as usize >= programs.len());
            }
        }
        // Said outright: mulpd xmm1, xmm2 of (1.5, 3) by (3, -1); minps xmm3, xmm4
        // takes the second of two zeros and of what is not a number; vsqrtpd xmm5,
        // xmm6 with the upper half made nothing; cmpltps xmm7, xmm0.
        let code = [0x66, 0x0f, 0x59, 0xca, 0x0f, 0x5d, 0xdc, 0xc5, 0xf9, 0x51, 0xee, 0x0f, 0xc2, 0xf8, 1, 0x0f, 0x05];
        let s = |a: f32, b: f32| a.to_bits() as u64 | (b.to_bits() as u64) << 32;
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[2], c.xmm[3]) = (1.5f64.to_bits(), 3.0f64.to_bits());
            (c.xmm[4], c.xmm[5]) = (3.0f64.to_bits(), (-1.0f64).to_bits());
            (c.xmm[6], c.xmm[7]) = (s(0.0, f32::NAN), s(2.0, 5.0));
            (c.xmm[8], c.xmm[9]) = (s(-0.0, 1.0), s(7.0, 4.0));
            (c.xmm[12], c.xmm[13], c.ymm[10]) = (16.0f64.to_bits(), 2.25f64.to_bits(), 9);
            (c.xmm[14], c.xmm[15]) = (s(1.0, 2.0), s(3.0, 0.0));
            (c.xmm[0], c.xmm[1]) = (s(2.0, 2.0), s(3.0, f32::NAN));
        });
        assert_eq!((c.xmm[2], c.xmm[3]), (4.5f64.to_bits(), (-3.0f64).to_bits()));
        assert_eq!((c.xmm[6], c.xmm[7]), (s(-0.0, 1.0), s(2.0, 4.0)));
        assert_eq!((c.xmm[10], c.xmm[11], c.ymm[10]), (4.0f64.to_bits(), 1.5f64.to_bits(), 0));
        assert_eq!((c.xmm[14], c.xmm[15]), (0xffff_ffff, 0));
        // And the smaller of a quiet "not a number" says an invalid operation.
        assert_eq!(c.mxcsr & 1, 1);
    }

    #[test]
    fn packed_arithmetic_of_floats_of_256_bits() {
        // R256. ADD, MUL, SUB, MIN, DIV, MAX and SQRT of four doubles and of eight
        // singles, as an Ivy Bridge and as a Haswell: of registers every way they
        // can be one, of the upper eight, and with the operand in memory; R255's
        // numbers in each half, so that what is not a number is in the lower half
        // alone, the upper alone, both and neither. Held to the interpreter (the
        // registers whole, MXCSR, the marks).
        let doubles = [0.0, -0.0, 1.0, -1.0, 1.5, 0.1, 3.0, 1e308, -1e308, 1e-200, 5e-324, f64::MIN_POSITIVE, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, f64::from_bits(0x7ff0_0000_0000_0001)];
        let singles = [0.0, -0.0, 1.0, -1.0, 1.5, 0.1, 3.0, 3e38, -3e38, 1e-30, 1e-45, f32::MIN_POSITIVE, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, f32::from_bits(0x7f80_0001)];
        let n = doubles.len();
        let halves = |double: bool, i: usize, j: usize| -> (u64, u64) {
            if double {
                (doubles[i % n].to_bits(), doubles[j % n].to_bits())
            } else {
                let s = |k: usize| singles[k % n].to_bits() as u64;
                (s(i) | s(j) << 32, s(i + j + 5) | s(i * 3 + j + 1) << 32)
            }
        };
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            for double in [true, false] {
                let mut code = Vec::new();
                let mut programs = Vec::new();
                for op in [0x58u8, 0x59, 0x5c, 0x5d, 0x5e, 0x5f, 0x51] {
                    for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(8))] {
                        programs.push(CODE + code.len() as u64);
                        code.extend(vex3(1, double as u8, true, op, reg, if op == 0x51 { 0 } else { v }, rm));
                        code.extend([0x0f, 0x05]);
                    }
                }
                for check in [true, false] {
                    let mut m = guest(&code, &[0; 64]);
                    let mut jit = Jit::new(check, 1).unwrap();
                    for a in 0..n {
                        for b in 0..n {
                            // (the lower half, the upper half) of the first source and of the operand
                            let x = (halves(double, a, a + b + 1), halves(double, a + 3 * b + 2, b + 5));
                            let y = (halves(double, b, 2 * a + b + 3), halves(double, 2 * b + 7, a + 11));
                            for (i, word) in [y.0 .0, y.0 .1, y.1 .0, y.1 .1].into_iter().enumerate() {
                                m.write_bytes(DATA + 8 + 8 * i as u64, &word.to_le_bytes()).unwrap();
                            }
                            for &rip in &programs {
                                both(&mut jit, &mut m, rip, &|cpu| {
                                    for (r, value) in [(1, x), (2, y), (3, y), (9, x), (10, y), (11, x)] {
                                        (cpu.xmm[2 * r], cpu.xmm[2 * r + 1]) = value.0;
                                        (cpu.ymm[2 * r], cpu.ymm[2 * r + 1]) = value.1;
                                    }
                                    cpu.reg[RSI] = DATA;
                                });
                            }
                        }
                    }
                    assert!(jit.stats.entered as usize >= programs.len());
                }
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        // Said outright, as an Ivy Bridge: vmulpd ymm1, ymm2, ymm3; vmaxpd ymm4,
        // ymm2, ymm3 takes the second of two zeros and of what is not a number, in
        // the upper half too; vsqrtps ymm5, ymm6.
        let code = [0xc5, 0xed, 0x59, 0xcb, 0xc5, 0xed, 0x5f, 0xe3, 0xc5, 0xfc, 0x51, 0xee, 0x0f, 0x05];
        let d = |x: f64| x.to_bits();
        let s = |a: f32, b: f32| a.to_bits() as u64 | (b.to_bits() as u64) << 32;
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (d(1.5), d(3.0), d(0.0), d(f64::NAN));
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (d(3.0), d(-1.0), d(-0.0), d(8.0));
            (c.xmm[12], c.xmm[13], c.ymm[12], c.ymm[13]) = (s(4.0, 9.0), s(16.0, 25.0), s(1.0, 0.25), s(36.0, 49.0));
        });
        assert_eq!((c.xmm[2], c.xmm[3], c.ymm[2]), (d(4.5), d(-3.0), d(-0.0)));
        assert_eq!(c.ymm[3] & 0x7ff8_0000_0000_0000, 0x7ff8_0000_0000_0000);
        assert_eq!((c.xmm[8], c.xmm[9], c.ymm[8], c.ymm[9]), (d(3.0), d(3.0), d(-0.0), d(8.0)));
        assert_eq!((c.xmm[10], c.xmm[11], c.ymm[10], c.ymm[11]), (s(2.0, 3.0), s(4.0, 5.0), s(1.0, 0.5), s(6.0, 7.0)));
        assert_eq!((c.in_use, c.mxcsr & 1), (6, 1));
    }

    #[test]
    fn permutes_and_broadcasts_of_256_bits() {
        // R256. VPERMILPD by every byte that says something of its own (and two
        // with the bits that say nothing set), VPERM2F128 by every byte, and
        // VBROADCASTSS and VBROADCASTSD from memory: of registers every way they
        // can be one, of the upper eight, and with the operand in memory; as an
        // Ivy Bridge and as a Haswell, held to the interpreter.
        use crate::jit::translate::translate;
        let data: Vec<u8> = (0..64u8).map(|i| 0xa0 ^ i.wrapping_mul(7)).collect();
        let word = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        let set = |c: &mut Cpu| {
            c.reg[RSI] = DATA;
            for i in 0..32 {
                c.xmm[i] = 0x0101_0101_0101_0101 * (i as u64 + 1);
                c.ymm[i] = 0x8080_8080_8080_8080 | i as u64;
            }
        };
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            let mut code = Vec::new();
            let mut programs = Vec::new();
            let mut add = |form: Vec<u8>, byte: Option<u8>| {
                programs.push(CODE + code.len() as u64);
                code.extend(form);
                code.extend(byte);
                code.extend([0x0f, 0x05]);
            };
            for byte in (0..16u8).chain([0xf5, 0xa0]) {
                for (reg, rm) in [(1, Ok(2)), (1, Ok(1)), (9, Ok(12)), (3, Err(8))] {
                    add(vex3(3, 1, true, 0x05, reg, 0, rm), Some(byte));
                }
            }
            for byte in 0..=255u8 {
                add(vex3(3, 1, true, 0x06, 1, 2, Ok(3)), Some(byte));
            }
            for byte in [0x00, 0x01, 0x02, 0x03, 0x10, 0x12, 0x13, 0x20, 0x21, 0x23, 0x30, 0x31, 0x32, 0x08, 0x80, 0x88, 0x18, 0x81, 0x47, 0xf5] {
                for (reg, v, rm) in [(1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(8))] {
                    add(vex3(3, 1, true, 0x06, reg, v, rm), Some(byte));
                }
            }
            for op in [0x18, 0x19] {
                for (reg, rm) in [(1, Err(8)), (9, Err(3))] {
                    add(vex3(2, 1, true, op, reg, 0, rm), None);
                }
                // From a register: a Haswell's.
                if haswell {
                    for (reg, rm) in [(1, Ok(2)), (1, Ok(1)), (9, Ok(12))] {
                        add(vex3(2, 1, true, op, reg, 0, rm), None);
                    }
                }
            }
            for check in [true, false] {
                let mut m = guest(&code, &data);
                let mut jit = Jit::new(check, 1).unwrap();
                for &rip in &programs {
                    assert_eq!(translate(&m, rip, false).map(|b| b.starts.len()), Some(1), "at {:#x}", rip - CODE);
                    both(&mut jit, &mut m, rip, &set);
                }
                assert!(jit.stats.entered as usize >= programs.len());
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        // Said outright. vpermilpd ymm1, ymm2, 6: the lower half as it is, the
        // upper turned round. vperm2f128 ymm4, ymm2, ymm3, 0x31: the two upper
        // halves; ymm5, ymm2, ymm3, 0x08: nothing, and the first source's lower.
        // vbroadcastss ymm6, [rsi+8]; vbroadcastsd ymm7, [rsi+16].
        let code = [
            &[0xc4, 0xe3, 0x7d, 0x05, 0xca, 0x06][..],
            &[0xc4, 0xe3, 0x6d, 0x06, 0xe3, 0x31],
            &[0xc4, 0xe3, 0x6d, 0x06, 0xeb, 0x08],
            &[0xc4, 0xe2, 0x7d, 0x18, 0x76, 0x08],
            &[0xc4, 0xe2, 0x7d, 0x19, 0x7e, 0x10],
            &[0x0f, 0x05],
        ]
        .concat();
        let (c, _) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (1, 2, 3, 4);
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (5, 6, 7, 8);
        });
        assert_eq!((c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]), (1, 2, 4, 3));
        assert_eq!((c.xmm[8], c.xmm[9], c.ymm[8], c.ymm[9]), (3, 4, 7, 8));
        assert_eq!((c.xmm[10], c.xmm[11], c.ymm[10], c.ymm[11]), (0, 0, 1, 2));
        let single = word(8) & 0xffff_ffff;
        let all = single | single << 32;
        assert_eq!((c.xmm[12], c.xmm[13], c.ymm[12], c.ymm[13]), (all, all, all, all));
        assert_eq!((c.xmm[14], c.xmm[15], c.ymm[14], c.ymm[15]), (word(16), word(16), word(16), word(16)));
        assert_eq!(c.in_use, 6);
    }

    #[test]
    fn shifts_and_shuffles_of_256_bits() {
        // R257. Of 256 bits, held to the interpreter: the shifts by a constant
        // (every field translated, at counts below, at and above each width),
        // VPSHUFD, VPSHUFB, VPALIGNR, the halves put in and taken out, and
        // VPERM2I128; of registers every way they can be one, of the upper eight,
        // and with the operand in memory. As an Ivy Bridge the two of AVX's own.
        use crate::jit::translate::translate;
        let data: Vec<u8> = (0..64u8).map(|i| 0x35 ^ i.wrapping_mul(29)).collect();
        let set = |c: &mut Cpu| {
            c.reg[RSI] = DATA;
            for i in 0..32 {
                c.xmm[i] = telling(i as u64 + 1);
                c.ymm[i] = telling(i as u64 + 101);
            }
        };
        let forms3 = [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 1, Ok(1)), (1, 2, Ok(2)), (9, 10, Ok(11)), (1, 2, Err(8))];
        let forms2 = [(1, Ok(2)), (1, Ok(1)), (9, Ok(12)), (3, Err(8))];
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            let mut code = Vec::new();
            let mut programs = Vec::new();
            let mut add = |form: Vec<u8>, byte: Option<u8>| {
                programs.push(CODE + code.len() as u64);
                code.extend(form);
                code.extend(byte);
                code.extend([0x0f, 0x05]);
            };
            if haswell {
                for (op, fields) in [(0x71, &[2, 4, 6][..]), (0x72, &[2, 4, 6]), (0x73, &[2, 3, 6, 7])] {
                    for &field in fields {
                        for by in [0, 1, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 255] {
                            for (v, rm) in [(1, Ok(2)), (1, Ok(1)), (9, Ok(12))] {
                                add(vex3(1, 1, true, op, field, v, rm), Some(by));
                            }
                        }
                    }
                }
                for byte in [0x00, 0x55, 0xaa, 0xff, 0x1b, 0xe4, 0x4e, 0xb1, 0x93, 0x39, 0xc6] {
                    for (reg, rm) in forms2 {
                        add(vex3(1, 1, true, 0x70, reg, 0, rm), Some(byte));
                    }
                }
                for (reg, v, rm) in forms3 {
                    add(vex3(2, 1, true, 0x00, reg, v, rm), None);
                }
                for byte in [0, 1, 5, 8, 15, 16, 17, 24, 31, 32, 33, 255] {
                    for (reg, v, rm) in forms3 {
                        add(vex3(3, 1, true, 0x0f, reg, v, rm), Some(byte));
                    }
                }
                for byte in [0x00, 0x01, 0x02, 0x03, 0x20, 0x31, 0x13, 0x08, 0x80, 0x88, 0xf5] {
                    for (reg, v, rm) in forms3 {
                        add(vex3(3, 1, true, 0x46, reg, v, rm), Some(byte));
                    }
                }
            }
            for (put, take) in if haswell { vec![(0x18, 0x19), (0x38, 0x39)] } else { vec![(0x18, 0x19)] } {
                for byte in [0, 1, 2, 3, 0xfe] {
                    for (reg, v, rm) in forms3 {
                        add(vex3(3, 1, true, put, reg, v, rm), Some(byte));
                    }
                    for (reg, rm) in forms2 {
                        add(vex3(3, 1, true, take, reg, 0, rm), Some(byte));
                    }
                }
            }
            for check in [true, false] {
                let mut m = guest(&code, &data);
                let mut jit = Jit::new(check, 1).unwrap();
                for &rip in &programs {
                    assert_eq!(translate(&m, rip, false).map(|b| b.starts.len()), Some(1), "at {:#x}", rip - CODE);
                    both(&mut jit, &mut m, rip, &set);
                }
                assert!(jit.stats.entered as usize >= programs.len());
            }
        }
        // Said outright, as a Haswell. vpshufd ymm1, ymm2, 0x1b: each half's four
        // turned round. vpsrldq ymm3, ymm2, 4: each half four bytes down.
        // vpslld ymm4, ymm2, 8. vextracti128 xmm5, ymm2, 1. vinserti128 ymm6,
        // ymm2, xmm7, 0. vpalignr ymm8, ymm2, ymm7, 8: the operand's upper eight
        // bytes of each half, then the first source's lower.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let code = [
            &[0xc5, 0xfd, 0x70, 0xca, 0x1b][..],
            &[0xc5, 0xe5, 0x73, 0xda, 0x04],
            &[0xc5, 0xdd, 0x72, 0xf2, 0x08],
            &[0xc4, 0xe3, 0x7d, 0x39, 0xd5, 0x01],
            &[0xc4, 0xe3, 0x6d, 0x38, 0xf7, 0x00],
            &[0xc4, 0x63, 0x6d, 0x0f, 0xc7, 0x08],
            &[0x0f, 0x05],
        ]
        .concat();
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (0x2222_2222_1111_1111, 0x4444_4444_3333_3333, 0x6666_6666_5555_5555, 0x8888_8888_7777_7777);
            (c.xmm[14], c.xmm[15], c.ymm[14], c.ymm[15]) = (0xa1a1_a1a1_a0a0_a0a0, 0xa3a3_a3a3_a2a2_a2a2, 0xa5a5_a5a5_a4a4_a4a4, 0xa7a7_a7a7_a6a6_a6a6);
            (c.xmm[10], c.xmm[11], c.ymm[10], c.ymm[11]) = (9, 9, 9, 9);
        });
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], [0x3333_3333_4444_4444, 0x1111_1111_2222_2222, 0x7777_7777_8888_8888, 0x5555_5555_6666_6666]);
        assert_eq!([c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]], [0x3333_3333_2222_2222, 0x0000_0000_4444_4444, 0x7777_7777_6666_6666, 0x0000_0000_8888_8888]);
        assert_eq!([c.xmm[8], c.xmm[9], c.ymm[8], c.ymm[9]], [0x2222_2200_1111_1100, 0x4444_4400_3333_3300, 0x6666_6600_5555_5500, 0x8888_8800_7777_7700]);
        assert_eq!([c.xmm[10], c.xmm[11], c.ymm[10], c.ymm[11]], [0x6666_6666_5555_5555, 0x8888_8888_7777_7777, 0, 0]);
        assert_eq!([c.xmm[12], c.xmm[13], c.ymm[12], c.ymm[13]], [0xa1a1_a1a1_a0a0_a0a0, 0xa3a3_a3a3_a2a2_a2a2, 0x6666_6666_5555_5555, 0x8888_8888_7777_7777]);
        assert_eq!([c.xmm[16], c.xmm[17], c.ymm[16], c.ymm[17]], [0xa3a3_a3a3_a2a2_a2a2, 0x2222_2222_1111_1111, 0xa7a7_a7a7_a6a6_a6a6, 0x6666_6666_5555_5555]);
        assert_eq!(c.in_use, 6);
    }

    #[test]
    fn fma_of_every_element_as_a_haswell() {
        // R258. The eighteen (the twelve, and VFMADDSUB and VFMSUBADD in their
        // three orders), of doubles and of singles, at 128 bits and at 256: of
        // three registers, with two or all of them one, of the upper eight, and
        // with the operand in memory; over R248's numbers, laid so that each
        // element of each register is another of them (what is not a number
        // comes in one element alone, in the upper half alone, in the addend
        // alone). Held to the interpreter (the registers whole, MXCSR, the mark).
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let doubles: [f64; 9] = [0.0, 1.0, -1.0, 1.0 + f64::EPSILON, 0.1, 1e308, 5e-324, f64::INFINITY, f64::NAN];
        let singles: [f32; 9] = [0.0, 1.0, -1.0, 1.0 + f32::EPSILON, 0.1, 3e38, 1e-45, f32::INFINITY, f32::NAN];
        // More, for the second going: both signs of nothing, of infinity and of
        // the largest, numbers that cancel, and a signalling "not a number".
        let doubles2: [f64; 9] = [-0.0, 1.5, 3.0, -1e308, 2.0 * f64::MIN_POSITIVE, 1e-200, 1e200, f64::NEG_INFINITY, f64::from_bits(0x7ff0_0000_0000_0001)];
        let singles2: [f32; 9] = [-0.0, 1.5, 3.0, -3e38, 2.0 * f32::MIN_POSITIVE, 1e-30, 1e30, f32::NEG_INFINITY, f32::from_bits(0x7f80_0001)];
        // A register's four words from one number's place: element k is the
        // number at (k + 1) times the place and 2k on.
        let words = |double: bool, more: bool, i: usize| -> [u64; 4] {
            let at = |k: usize| (i * (k + 1) + 2 * k) % 9;
            let d = |k: usize| if more { doubles2[at(k)] } else { doubles[at(k)] }.to_bits();
            let f = |k: usize| if more { singles2[at(k)] } else { singles[at(k)] }.to_bits() as u64;
            if double {
                [d(0), d(1), d(2), d(3)]
            } else {
                [f(0) | f(1) << 32, f(2) | f(3) << 32, f(4) | f(5) << 32, f(6) | f(7) << 32]
            }
        };
        let ops: Vec<u8> = [0x90u8, 0xa0, 0xb0].iter().flat_map(|h| [6u8, 7, 8, 0xa, 0xc, 0xe].map(|l| h | l)).collect();
        let forms = [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(8)), (1, 1, Err(8))];
        for more in [false, true] {
            for double in [true, false] {
                for long in [false, true] {
                    let mut code = Vec::new();
                    let mut programs = Vec::new();
                    for &op in &ops {
                        // (The second going: one order of each kind.)
                        if more && op >> 4 != [0x9, 0xa, 0xb][(op & 0xf) as usize % 3] {
                            continue;
                        }
                        for &(reg, v, rm) in &forms {
                            programs.push(CODE + code.len() as u64);
                            let mut one = vexg(2, 1, double, op, reg, v, rm);
                            one[2] |= (long as u8) << 2;
                            code.extend(one);
                            code.extend([0x0f, 0x05]);
                        }
                    }
                    for check in [true, false] {
                        let mut m = guest(&code, &[0; 64]);
                        let mut jit = Jit::new(check, 1).unwrap();
                        for a in 0..9 {
                            for b in 0..9 {
                                for c in 0..9 {
                                    for (i, word) in words(double, more, c).into_iter().enumerate() {
                                        m.write_bytes(DATA + 8 + 8 * i as u64, &word.to_le_bytes()).unwrap();
                                    }
                                    for &rip in &programs {
                                        both(&mut jit, &mut m, rip, &|cpu| {
                                            for (r, i) in [(1, a), (2, b), (3, c), (9, a), (10, b), (11, c)] {
                                                let w = words(double, more, i);
                                                (cpu.xmm[2 * r], cpu.xmm[2 * r + 1], cpu.ymm[2 * r], cpu.ymm[2 * r + 1]) = (w[0], w[1], w[2], w[3]);
                                            }
                                            cpu.reg[RSI] = DATA;
                                        });
                                    }
                                }
                            }
                        }
                        assert!(jit.stats.entered as usize >= programs.len());
                    }
                }
            }
        }
        // Said outright. vfmadd231pd ymm1, ymm2, ymm3: the register written and
        // the product. vfmaddsub132pd xmm4, xmm5, xmm6: the register written by
        // the operand, less vvvv's in the even element and with it in the odd,
        // and the upper half nothing. vfmadd213pd ymm7, ymm8, ymm9 rounds once,
        // in the upper half too. vfnmsub231ps xmm10, xmm11, xmm12: the product
        // and the register written, both signs turned.
        let near = 1.0 + f64::EPSILON;
        let code = [
            vexg(2, 1, true, 0xb8, 1, 2, Ok(3)),
            vexg(2, 1, true, 0x96, 4, 5, Ok(6)),
            vexg(2, 1, true, 0xa8, 7, 8, Ok(9)),
            vexg(2, 1, false, 0xbe, 10, 11, Ok(12)),
            vec![0x0f, 0x05],
        ]
        .concat();
        let mut code = code;
        code[2] |= 4;
        code[12] |= 4;
        let d = |x: f64| x.to_bits();
        let s = |a: f32, b: f32| a.to_bits() as u64 | (b.to_bits() as u64) << 32;
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]) = (d(1.0), d(2.0), d(3.0), d(4.0));
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (d(10.0), d(10.0), d(10.0), d(-10.0));
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (d(1.0), d(2.0), d(3.0), d(4.0));
            (c.xmm[8], c.xmm[9], c.ymm[8], c.ymm[9]) = (d(2.0), d(3.0), 7, 7);
            (c.xmm[10], c.xmm[11]) = (d(1.0), d(1.0));
            (c.xmm[12], c.xmm[13]) = (d(5.0), d(7.0));
            for r in [7, 8] {
                (c.xmm[2 * r], c.xmm[2 * r + 1], c.ymm[2 * r], c.ymm[2 * r + 1]) = (d(near), d(2.0), d(1.0), d(near));
            }
            (c.xmm[18], c.xmm[19], c.ymm[18], c.ymm[19]) = (d(-(near * near)), d(1.0), d(0.5), d(-(near * near)));
            (c.xmm[20], c.xmm[21]) = (s(1.0, 2.0), s(3.0, 4.0));
            (c.xmm[22], c.xmm[23]) = (s(2.0, 2.0), s(2.0, 2.0));
            (c.xmm[24], c.xmm[25]) = (s(5.0, 5.0), s(5.0, -5.0));
        });
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], [d(11.0), d(22.0), d(33.0), d(-36.0)]);
        assert_eq!([c.xmm[8], c.xmm[9], c.ymm[8], c.ymm[9]], [d(9.0), d(22.0), 0, 0]);
        assert_eq!([c.xmm[14], c.xmm[15], c.ymm[14], c.ymm[15]], [d(f64::EPSILON * f64::EPSILON), d(5.0), d(1.5), d(f64::EPSILON * f64::EPSILON)]);
        assert_eq!([c.xmm[20], c.xmm[21], c.ymm[20], c.ymm[21]], [s(-11.0, -12.0), s(-13.0, 6.0), 0, 0]);
        assert_eq!(c.in_use, 6);
    }

    #[test]
    fn blends_by_a_register_of_256_bits() {
        // R258. VBLENDVPS and VBLENDVPD as an Ivy Bridge and as a Haswell, and
        // VPBLENDVB as a Haswell: of registers every way they can be one (the
        // one that chooses too), of the upper eight, and with the operand in
        // memory; over bytes whose signs differ. Held to the interpreter.
        use crate::jit::translate::translate;
        let data: Vec<u8> = (0..64u8).map(|i| 0x35 ^ i.wrapping_mul(29)).collect();
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            let mut code = Vec::new();
            let mut programs = Vec::new();
            for op in if haswell { vec![0x4a, 0x4b, 0x4c] } else { vec![0x4a, 0x4b] } {
                for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(8))] {
                    for by in [4, 1, 2, 3, 12] {
                        programs.push(CODE + code.len() as u64);
                        code.extend(vex3(3, 1, true, op, reg, v, rm));
                        code.extend([by << 4, 0x0f, 0x05]);
                    }
                }
            }
            for check in [true, false] {
                let mut m = guest(&code, &data);
                let mut jit = Jit::new(check, 1).unwrap();
                for seed in [1, 40, 77] {
                    for &rip in &programs {
                        assert_eq!(translate(&m, rip, false).map(|b| b.starts.len()), Some(1), "at {:#x}", rip - CODE);
                        both(&mut jit, &mut m, rip, &|c| {
                            c.reg[RSI] = DATA;
                            for i in 0..32 {
                                c.xmm[i] = telling(i as u64 + seed);
                                c.ymm[i] = telling(i as u64 + seed + 100);
                            }
                        });
                    }
                }
                assert!(jit.stats.entered as usize >= programs.len());
            }
        }
        // Said outright, as an Ivy Bridge: vblendvpd ymm1, ymm2, ymm3, ymm4 takes
        // the operand's double where the sign of ymm4's is set.
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        let mut code = vex3(3, 1, true, 0x4b, 1, 2, Ok(3));
        code.extend([0x40, 0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (1, 2, 3, 4);
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (11, 12, 13, 14);
            (c.xmm[8], c.xmm[9], c.ymm[8], c.ymm[9]) = (1 << 63, 0x7fff_ffff_ffff_ffff, 0, u64::MAX);
        });
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], [11, 2, 3, 14]);
        assert_eq!(c.in_use, 6);
    }

    #[test]
    fn an_instruction_that_faults_at_its_write_changes_nothing() {
        // R275. Each instruction that writes memory, where memory may be read
        // and not written: the interpreter's fault leaves the flags, every
        // register and memory as they were, from all six flags set and from
        // none. And by a block: the same.
        const SHUT: u64 = DATA + 0x10_0000;
        const VALUE: u64 = 0x8000_0001_8000_0003;
        let cases: &[(&str, &[u8])] = &[
            ("add [rdi], eax", &[0x01, 0x07]), ("or", &[0x09, 0x07]), ("adc", &[0x11, 0x07]), ("sbb", &[0x19, 0x07]),
            ("and", &[0x21, 0x07]), ("sub", &[0x29, 0x07]), ("xor", &[0x31, 0x07]),
            ("add [rdi], 5", &[0x83, 0x07, 5]), ("adc [rdi], 5", &[0x83, 0x17, 5]), ("sub [rdi], 5", &[0x83, 0x2f, 5]), ("and [rdi], 5", &[0x83, 0x27, 5]),
            ("add of 8 bits", &[0x00, 0x07]), ("add of 16", &[0x66, 0x01, 0x07]), ("add of 64", &[0x48, 0x01, 0x07]), ("adc of 64", &[0x48, 0x11, 0x07]),
            ("inc", &[0xff, 0x07]), ("dec", &[0xff, 0x0f]), ("inc of 8 bits", &[0xfe, 0x07]), ("neg", &[0xf7, 0x1f]), ("not", &[0xf7, 0x17]),
            ("shl by 1", &[0xd1, 0x27]), ("shr by 1", &[0xd1, 0x2f]), ("sar by 1", &[0xd1, 0x3f]), ("shl by 3", &[0xc1, 0x27, 3]), ("sar of 64 by 3", &[0x48, 0xc1, 0x3f, 3]), ("shr by cl", &[0xd3, 0x2f]), ("shr of 8 bits", &[0xd0, 0x2f]), ("shr of 64", &[0x48, 0xd1, 0x2f]),
            ("rol by 1", &[0xd1, 0x07]), ("ror by 3", &[0xc1, 0x0f, 3]), ("rcl by 1", &[0xd1, 0x17]), ("rcr by 1", &[0xd1, 0x1f]),
            ("shld by 3", &[0x0f, 0xa4, 0x07, 3]), ("shrd by 3", &[0x0f, 0xac, 0x07, 3]), ("shld by cl", &[0x0f, 0xa5, 0x07]),
            ("xadd [rdi], edx", &[0x0f, 0xc1, 0x17]), ("xadd of 8 bits", &[0x0f, 0xc0, 0x17]), ("cmpxchg", &[0x0f, 0xb1, 0x17]), ("cmpxchg, not the same", &[0x0f, 0xb1, 0x0f]),
            ("lock add", &[0xf0, 0x01, 0x07]), ("lock adc", &[0xf0, 0x11, 0x07]), ("lock inc", &[0xf0, 0xff, 0x07]), ("lock xadd", &[0xf0, 0x0f, 0xc1, 0x17]), ("lock cmpxchg", &[0xf0, 0x0f, 0xb1, 0x17]),
            ("lock cmpxchg, not the same", &[0xf0, 0x0f, 0xb1, 0x0f]), ("lock neg", &[0xf0, 0xf7, 0x1f]),
            ("bts", &[0x0f, 0xab, 0x0f]), ("btr", &[0x0f, 0xb3, 0x0f]), ("btc", &[0x0f, 0xbb, 0x0f]), ("bts by 4", &[0x0f, 0xba, 0x2f, 4]), ("lock bts", &[0xf0, 0x0f, 0xab, 0x0f]),
            ("xchg", &[0x87, 0x07]), ("mov", &[0x89, 0x07]), ("movsd", &[0xa5]), ("stosd", &[0xab]), ("rep movsq", &[0xf3, 0x48, 0xa5]), ("rep stosb", &[0xf3, 0xaa]),
            ("cmpxchg8b", &[0x0f, 0xc7, 0x0f]), ("cmpxchg16b", &[0x48, 0x0f, 0xc7, 0x0f]),
            ("setc [rdi]", &[0x0f, 0x92, 0x07]), ("pop [rdi]", &[0x8f, 0x07]), ("movnti", &[0x0f, 0xc3, 0x07]),
            // With RSP where nothing may be written.
            ("push rax", &[0x50]), ("push 5", &[0x6a, 0x05]), ("push [rsi]", &[0xff, 0x36]), ("call rsi", &[0xff, 0xd6]), ("call +0", &[0xe8, 0, 0, 0, 0]), ("pushfq", &[0x9c]),
        ];
        for &(name, one) in cases {
            let on_stack = matches!(one[0], 0x50 | 0x6a | 0x9c | 0xe8) || one == [0xff, 0x36] || one == [0xff, 0xd6];
            let mut code = one.to_vec();
            code.extend([0x0f, 0x05]);
            for flags in [0x8d5u64, 0] {
                for by_blocks in [false, true] {
                    let mut m = guest(&code, &[0x33; 64]);
                    m.map(SHUT, 4096, R | W).unwrap();
                    m.write_bytes(SHUT, &VALUE.to_le_bytes()).unwrap();
                    m.write_bytes(SHUT + 8, &0x1111_2222_3333_4444u64.to_le_bytes()).unwrap();
                    m.protect(SHUT, 4096, R).unwrap();
                    let mut c = Cpu::new(CODE, DATA + 4096);
                    for r in 0..16 {
                        c.reg[r] = 0x0101_0101_0101_0101 * (r as u64 + 2);
                    }
                    // EDX:EAX is what CMPXCHG and its two find there; RCX is small,
                    // a count and a bit's number.
                    (c.reg[RAX], c.reg[RDX], c.reg[crate::cpu::RCX], c.reg[crate::cpu::RDI], c.reg[RSI]) = (0x8000_0003, 0x8000_0001, 3, SHUT, DATA);
                    if name.ends_with("not the same") {
                        c.reg[RAX] = 77;
                    }
                    c.reg[crate::cpu::RSP] = if on_stack { SHUT + 4096 } else { DATA + 2048 };
                    if one == [0x8f, 0x07] {
                        m.write_bytes(DATA + 2048, &5u64.to_le_bytes()).unwrap();
                    }
                    c.rflags = 0x202 | flags;
                    let before = (c.reg, c.rflags, c.rip);
                    let stop = if by_blocks {
                        let mut jit = Jit::new(false, 1).unwrap();
                        let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("{name}: it went on") };
                        cpu::settle(&mut c);
                        stop
                    } else {
                        cpu::step(&mut c, &mut m).expect_err(name)
                    };
                    let Stop::Fault(f) = stop else { panic!("{name}: {stop:?}") };
                    assert_eq!(f.access, Access::Write, "{name}");
                    assert_eq!(c.rip, before.2, "{name}: RIP");
                    assert_eq!(c.rflags & 0x8d5, flags, "{name} from {flags:#x}, by blocks {by_blocks}: the flags");
                    for r in 0..16 {
                        assert_eq!(c.reg[r], before.0[r], "{name}, by blocks {by_blocks}: register {r}");
                    }
                    let mut there = [0u8; 16];
                    m.read_bytes(SHUT, &mut there).unwrap();
                    assert_eq!(u64::from_le_bytes(there[..8].try_into().unwrap()), VALUE, "{name}: memory");
                }
            }
        }
        // And where memory may be written the two that were mended do what they
        // did: pop [rdi] moves RSP and writes what was there; xadd [rdi], edx
        // leaves the sum in memory and what memory held in the register, and of
        // a register with itself (xadd edx, edx) the sum.
        let code = [0x8f, 0x07, 0x0f, 0xc1, 0x57, 0x08, 0x0f, 0xc1, 0xd2, 0x0f, 0x05];
        let mut m = guest(&code, &[0x33; 64]);
        let mut c = Cpu::new(CODE, DATA + 4096);
        (c.reg[crate::cpu::RDI], c.reg[crate::cpu::RSP], c.reg[RDX]) = (DATA + 16, DATA, 5);
        while cpu::step(&mut c, &mut m).unwrap() != Step::Syscall {}
        let mut there = [0u8; 16];
        m.read_bytes(DATA + 16, &mut there).unwrap();
        assert_eq!(c.reg[crate::cpu::RSP], DATA + 8);
        assert_eq!(there[..8], [0x33; 8]);
        assert_eq!(u32::from_le_bytes(there[8..12].try_into().unwrap()), 0x3333_3338);
        assert_eq!(c.reg[RDX], 0x6666_6666);
    }

    #[test]
    fn a_reader_of_the_flags_that_faults_in_a_block_has_them() {
        // R276. A writer of the flags and, in the same block, an instruction
        // that reads them with an operand in memory that may not be had: at
        // the fault the flags are the writer's, as the interpreter alone has
        // them; and with the page opened, as a handler would, the instruction
        // run again makes what the interpreter alone makes.
        const SHUT: u64 = DATA + 0x10_0000;
        const VALUE: u64 = 0x8000_0001_8000_0003;
        let writers: &[&[u8]] = &[
            &[0x39, 0xc8],             // cmp eax, ecx
            &[0x48, 0x39, 0xc1],       // cmp rcx, rax
            &[0x01, 0xc8],             // add eax, ecx
            &[0x48, 0x83, 0xc0, 0xff], // add rax, -1
            &[0x85, 0xc0],             // test eax, eax
            &[0x29, 0xc8],             // sub eax, ecx
        ];
        let readers: &[(&str, &[u8], bool)] = &[
            ("adc [rdi], edx", &[0x11, 0x17], true), ("sbb [rdi], edx", &[0x19, 0x17], true), ("adc [rdi], 5", &[0x83, 0x17, 5], true), ("sbb [rdi], 5", &[0x83, 0x1f, 5], true),
            ("adc qword [rdi], rdx", &[0x48, 0x11, 0x17], true), ("inc dword [rdi]", &[0xff, 0x07], true), ("dec qword [rdi]", &[0x48, 0xff, 0x0f], true),
            ("setb [rdi]", &[0x0f, 0x92, 0x07], true), ("setae [rdi]", &[0x0f, 0x93, 0x07], true), ("setl [rdi]", &[0x0f, 0x9c, 0x07], true), ("sete [rdi]", &[0x0f, 0x94, 0x07], true),
            ("adc edx, [rdi]", &[0x13, 0x17], false), ("sbb rdx, [rdi]", &[0x48, 0x1b, 0x17], false),
            ("cmovb edx, [rdi]", &[0x0f, 0x42, 0x17], false), ("cmovae edx, [rdi]", &[0x0f, 0x43, 0x17], false), ("cmovl rdx, [rdi]", &[0x48, 0x0f, 0x4c, 0x17], false), ("cmove edx, [rdi]", &[0x0f, 0x44, 0x17], false),
        ];
        let mut ran = 0;
        for writer in writers {
            for &(name, reader, writes) in readers {
              for writes_after in [false, true] {
                // The writer, the reader, and what reads the flags after it:
                // setb bl; seto r8b; sete r9b; sets r10b. Or first what writes
                // them all, so that past the reader nothing reads the writer's:
                // add esi, esi.
                let mut code = writer.to_vec();
                code.extend(reader);
                if writes_after {
                    code.extend([0x01, 0xf6]);
                }
                code.extend([0x0f, 0x92, 0xc3, 0x41, 0x0f, 0x90, 0xc0, 0x41, 0x0f, 0x94, 0xc1, 0x41, 0x0f, 0x98, 0xc2, 0x0f, 0x05]);
                for (rax, rcx) in [(1u64, 2u64), (2, 1), (5, 5), (0, 0), (0x7fff_ffff, 1), (u64::MAX, 1)] {
                    let begin = |m: &mut Mem| {
                        m.map(SHUT, 4096, R | W).unwrap();
                        m.write_bytes(SHUT, &VALUE.to_le_bytes()).unwrap();
                        m.protect(SHUT, 4096, if writes { R } else { 0 }).unwrap();
                        let mut c = Cpu::new(CODE, DATA + 4096);
                        (c.reg[RAX], c.reg[crate::cpu::RCX], c.reg[crate::cpu::RDI], c.reg[RDX]) = (rax, rcx, SHUT, 0x11);
                        c.rflags = 0x202;
                        c
                    };
                    // The interpreter alone: to the fault, and on with the page open.
                    let mut m = guest(&code, &[0x33; 64]);
                    let mut alone = begin(&mut m);
                    let stop = loop {
                        match cpu::step(&mut alone, &mut m) {
                            Ok(_) => {}
                            Err(stop) => break stop,
                        }
                    };
                    let at_fault = (alone.rip, alone.rflags & 0x8d5, alone.reg);
                    assert_eq!(alone.rip, CODE + writer.len() as u64, "{name}");
                    m.protect(SHUT, 4096, R | W).unwrap();
                    while cpu::step(&mut alone, &mut m).unwrap() != Step::Syscall {}
                    let mut made = [0u8; 8];
                    m.read_bytes(SHUT, &mut made).unwrap();
                    // By blocks.
                    let mut m = guest(&code, &[0x33; 64]);
                    let mut c = begin(&mut m);
                    let mut jit = Jit::new(false, 1).unwrap();
                    let Event::Stop(stopped) = jit.run(&mut c, &mut m) else { panic!("{name}: it went on") };
                    assert_eq!(stopped, stop, "{name}");
                    cpu::settle(&mut c);
                    assert_eq!((c.rip, c.rflags & 0x8d5, c.reg), at_fault, "{writer:02x?}; {name} of {rax:#x} and {rcx:#x}: at the fault");
                    ran += jit.stats.faults;
                    m.protect(SHUT, 4096, R | W).unwrap();
                    let Event::Syscall = jit.run(&mut c, &mut m) else { panic!("{name}: it did not go on") };
                    cpu::settle(&mut c);
                    let mut there = [0u8; 8];
                    m.read_bytes(SHUT, &mut there).unwrap();
                    assert_eq!((c.rip, c.rflags & 0x8d5, c.reg, there), (alone.rip, alone.rflags & 0x8d5, alone.reg, made), "{writer:02x?}; {name} of {rax:#x} and {rcx:#x}: after it");
                }
              }
            }
        }
        // Most of them met their fault in a block (a reader that the host's
        // flags do not answer is the interpreter's from the start).
        assert!(ran > 600, "{ran}");
    }

    #[test]
    fn shuffles_of_four_words_and_shifts_of_memory() {
        // R274. PSHUFLW and PSHUFHW by every byte, of registers (the same one
        // too), of memory, and behind VEX; SHL, SHR and SAR of memory of 32 and
        // 64 bits by one and by a constant, with every flag asked after them in
        // two orders. Held to the interpreter. Then what is not translated, and
        // a store that faults.
        use crate::jit::translate::translate;
        let with = |mut code: Vec<u8>, byte: u8| {
            code.push(byte);
            code
        };
        let values: [u64; 12] = [
            0x8000_0001, u64::MAX, 1, 0, 0x7fff_ffff_ffff_ffff, 0x4000_0000_4000_0000,
            0x8000_0000_0000_0000, 0xffff_ffff, 0x0123_4567_89ab_cdef, 2, 0x8000_0000_8000_0000, 0xc000_0000_0000_0003,
        ];
        let mut data = Vec::new();
        for v in values {
            data.extend(v.to_le_bytes());
        }
        for i in 0..64u64 {
            data.extend(telling(i + 9).to_le_bytes());
        }
        let mut code = Vec::new();
        let mut programs = Vec::new();
        let mut add = |code: &mut Vec<u8>, one: Vec<u8>| {
            programs.push(CODE + code.len() as u64);
            code.extend(one);
            code.extend([0x0f, 0x05]);
        };
        for (pre, pp) in [(0xf2, 3), (0xf3, 2)] {
            // pshuflw / pshufhw xmm1, xmm2, by every byte.
            for by in 0..=255u8 {
                add(&mut code, vec![pre, 0x0f, 0x70, 0xca, by]);
            }
            for by in [0u8, 0x1b, 0xe4, 0x4e, 0xff, 0x39, 0x93, 0x6c, 0xb1] {
                // xmm1, xmm1; xmm9, xmm10; xmm1, [rsi + 0x70]; and behind VEX,
                // from anywhere in memory.
                add(&mut code, vec![pre, 0x0f, 0x70, 0xc9, by]);
                add(&mut code, vec![pre, 0x45, 0x0f, 0x70, 0xca, by]);
                add(&mut code, vec![pre, 0x0f, 0x70, 0x4e, 0x70, by]);
                for (reg, rm) in [(1, Ok(2)), (1, Ok(1)), (9, Ok(11)), (1, Err(0x73))] {
                    add(&mut code, with(vex3(1, pp, false, 0x70, reg, 0, rm), by));
                }
            }
        }
        let shuffles = 2 * (256 + 9 * 7);
        // The shifts: of [rsi + disp8], then the flags asked.
        let asked: [&[u8]; 3] = [
            // setz dl; sets bl; setc cl; seto al; setp dil.
            &[0x0f, 0x94, 0xc2, 0x0f, 0x98, 0xc3, 0x0f, 0x92, 0xc1, 0x0f, 0x90, 0xc0, 0x40, 0x0f, 0x9a, 0xc7],
            // setc dl; seto bl; setz cl; sets al.
            &[0x0f, 0x92, 0xc2, 0x0f, 0x90, 0xc3, 0x0f, 0x94, 0xc1, 0x0f, 0x98, 0xc0],
            // jmp +0; setbe dl; setl bl; setg cl (a block that begins after it).
            &[0xeb, 0x00, 0x0f, 0x96, 0xc2, 0x0f, 0x9c, 0xc3, 0x0f, 0x9f, 0xc1],
        ];
        for wide in [false, true] {
            for field in [4u8, 5, 7, 6] {
                for by in [None, Some(1u8), Some(3), Some(31), Some(33), Some(63), Some(0x81)] {
                    for (i, disp) in [0u8, 8, 16, 24, 32, 40, 48, 56, 64, 72, 80, 88, 0x23, 0x0d].into_iter().enumerate() {
                        let mut one = if wide { vec![0x48] } else { vec![] };
                        one.extend([if by.is_some() { 0xc1 } else { 0xd1 }, 0x46 | field << 3, disp]);
                        one.extend(by);
                        // What is there after it: mov r9, [rsi + disp8].
                        one.extend([0x4c, 0x8b, 0x4e, disp]);
                        one.extend(asked[(i + field as usize + wide as usize) % 3]);
                        add(&mut code, one);
                    }
                }
            }
        }
        for check in [true, false] {
            let mut m = guest(&code, &data);
            let mut jit = Jit::new(check, 1).unwrap();
            jit.why = Some(Default::default());
            for seed in [1u64, 40, 2026] {
                for (i, &rip) in programs.iter().enumerate() {
                    assert!(translate(&m, rip, false).is_some(), "at {:#x}", rip - CODE);
                    // Memory as it began: a shift is of what the last one left
                    // otherwise, and soon of nothing.
                    m.write_bytes(DATA, &data).unwrap();
                    both(&mut jit, &mut m, rip, &|c| {
                        c.reg[RSI] = DATA;
                        for r in 0..32 {
                            c.xmm[r] = telling(seed * 131 + r as u64 * 7 + i as u64);
                            c.ymm[r] = telling(seed * 17 + r as u64 * 3 + i as u64 + 5);
                        }
                    });
                }
            }
            assert!(jit.stats.entered as usize >= programs.len());
            // Neither a shuffle nor a shift was the interpreter's.
            let ran: Vec<_> = jit.why.as_ref().unwrap().keys().filter(|k| k.contains(&0x70) && k.len() <= 4 || matches!(k.first(), Some(0xc1 | 0xd1)) || matches!(k.get(1), Some(0xc1 | 0xd1))).collect();
            assert!(ran.is_empty(), "the interpreter ran {ran:02x?}");
        }
        assert!(shuffles > 600 && programs.len() - shuffles > 700);
        // Not translated: the shuffles of 256 bits; the shifts of memory by
        // nothing, by CL, of 8 and 16 bits, and the rotations of memory.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let not: Vec<Vec<u8>> = vec![
            with(vex3(1, 3, true, 0x70, 1, 0, Ok(2)), 0x1b),
            with(vex3(1, 2, true, 0x70, 1, 0, Ok(2)), 0x1b),
            vec![0xc1, 0x6e, 0x10, 0],
            vec![0xc1, 0x6e, 0x10, 32],
            vec![0x48, 0xc1, 0x6e, 0x10, 64],
            vec![0xd3, 0x6e, 0x10],
            vec![0x48, 0xd3, 0x66, 0x10],
            vec![0xd0, 0x6e, 0x10],
            vec![0xc0, 0x6e, 0x10, 3],
            vec![0x66, 0xd1, 0x6e, 0x10],
            vec![0x66, 0xc1, 0x66, 0x10, 3],
            vec![0xd1, 0x46, 0x10],
            vec![0xd1, 0x4e, 0x10],
            vec![0xc1, 0x46, 0x10, 3],
            vec![0xd1, 0x56, 0x10],
            vec![0xd1, 0x5e, 0x10],
        ];
        let mut code = Vec::new();
        let mut starts = Vec::new();
        for one in &not {
            starts.push(CODE + code.len() as u64);
            code.extend(one);
            code.extend([0x0f, 0x05]);
        }
        let mut m = guest(&code, &data);
        for (&rip, one) in starts.iter().zip(&not) {
            assert!(translate(&m, rip, false).is_none(), "{one:02x?} is translated");
        }
        // And each of them runs, as the interpreter's.
        let mut jit = Jit::new(false, 1).unwrap();
        for &rip in &starts {
            both(&mut jit, &mut m, rip, &|c| {
                c.reg[RSI] = DATA;
                c.reg[crate::cpu::RCX] = 3;
                c.xmm[2] = telling(3);
                c.ymm[2] = telling(4);
            });
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        // A store that faults: cmp eax, ecx; shr dword [rdi], 1 (of 64 bits; by
        // 3), where memory may be read and not written. The fault is the
        // guest's at the shift and memory is as it was. (The flags there are
        // not the comparison's: the shift writes them all, so the comparison's
        // record is left out, which is ADR 0019's known limit, as with ADD to
        // memory. Alone in its block the shift leaves them as they were.)
        const SHUT: u64 = DATA + 0x10_0000;
        for shift in [&[0xd1, 0x2f][..], &[0x48, 0xd1, 0x2f], &[0xc1, 0x27, 3], &[0x48, 0xc1, 0x3f, 3]] {
            let mut code = vec![0x39, 0xc8];
            code.extend(shift);
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &data);
                m.map(SHUT, 4096, R | W).unwrap();
                m.write_bytes(SHUT, &0x8000_0000_0000_0003u64.to_le_bytes()).unwrap();
                m.protect(SHUT, 4096, R).unwrap();
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                (c.reg[RAX], c.reg[crate::cpu::RCX], c.reg[crate::cpu::RDI]) = (1, 2, SHUT);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(SHUT, Access::Write)), "{shift:02x?}");
                assert_eq!(c.rip, CODE + 2, "{shift:02x?}");
                let mut there = [0u8; 8];
                m.read_bytes(SHUT, &mut there).unwrap();
                assert_eq!(u64::from_le_bytes(there), 0x8000_0000_0000_0003, "{shift:02x?}");
            }
        }
    }

    #[test]
    fn conversions_roundings_sums_of_neighbours_packs_and_halves() {
        // R272. CVTPS2PD and CVTPD2PS; the roundings in every way the host has;
        // ADDSUB and HADD of doubles and singles; the four packs; MOVDDUP,
        // MOVSLDUP, MOVSHDUP; a half to memory. Legacy and behind VEX, of
        // registers (the same one too) and of memory, on numbers, halves, zeros
        // of both signs, infinities, denormals, what is too large for a single,
        // and what is not a number, quiet and not. Held to the interpreter.
        use crate::jit::translate::translate;
        let loud = f64::from_bits(0x7ff4_0000_0000_0001);
        let doubles = [1.0f64, -1.5, f64::NAN, 2.5, 0.0, -0.0, f64::INFINITY, 0.5, -f64::NAN, 1e300, f64::NEG_INFINITY, -2.5, 1e-320, 1e-40, loud, -0.5, 4503599627370497.0, 1.0 / 3.0, -1e300];
        let loud = f32::from_bits(0x7fa0_0001);
        let singles = [1.0f32, f32::NAN, -0.0, 0.0, 3.5, 1.5, f32::INFINITY, -f32::NAN, -2.5, 0.5, 1e-40, loud, f32::NEG_INFINITY, 8388609.0, -0.5, 1.0 / 3.0, 3e38, -3e38, 2.5];
        let mut data = Vec::new();
        for i in 0..8 {
            data.extend(doubles[(i * 5 + 3) % 19].to_le_bytes());
        }
        for i in 0..16 {
            data.extend(singles[(i * 5 + 1) % 19].to_le_bytes());
        }
        data.extend([0x5a; 32]);
        let with = |mut code: Vec<u8>, byte: u8| {
            code.push(byte);
            code
        };
        // The ways of rounding that are translated, and those that are not.
        // (R282: all sixteen; down, up and cut off that say "not whole" too.)
        let ways: Vec<u8> = (0..16).collect();
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            let mut code = Vec::new();
            let mut programs = Vec::new();
            let mut add = |code: &mut Vec<u8>, kind: u8, one: Vec<u8>| {
                programs.push((CODE + code.len() as u64, kind));
                code.extend(one);
                code.extend([0x0f, 0x05]);
            };
            // cvtps2pd xmm1, xmm2; xmm1, xmm1; xmm9, xmm10; xmm1, [rsi + 0x44].
            // cvtpd2ps xmm1, xmm2; xmm1, xmm1; xmm1, [rsi + 0x10].
            for one in [&[0x0f, 0x5a, 0xca][..], &[0x0f, 0x5a, 0xc9], &[0x45, 0x0f, 0x5a, 0xca], &[0x0f, 0x5a, 0x4e, 0x44]] {
                add(&mut code, 1, one.to_vec());
            }
            for one in [&[0x66, 0x0f, 0x5a, 0xca][..], &[0x66, 0x0f, 0x5a, 0xc9], &[0x66, 0x0f, 0x5a, 0x4e, 0x10]] {
                add(&mut code, 0, one.to_vec());
            }
            for (reg, rm) in [(1, Ok(2)), (1, Ok(1)), (9, Ok(11)), (1, Err(0x44))] {
                add(&mut code, 1, vex3(1, 0, false, 0x5a, reg, 0, rm));
            }
            for (reg, rm) in [(1, Ok(2)), (1, Ok(1)), (9, Ok(11)), (1, Err(0x13))] {
                add(&mut code, 0, vex3(1, 1, false, 0x5a, reg, 0, rm));
            }
            // roundps, roundpd, roundss, roundsd: xmm1, xmm2; xmm1, xmm1; from
            // memory (the packed at a multiple of 16).
            for &way in &ways {
                for (op, kind, at) in [(0x08, 1, 0x50), (0x09, 0, 0x10), (0x0a, 1, 0x44), (0x0b, 0, 0x18)] {
                    add(&mut code, kind, vec![0x66, 0x0f, 0x3a, op, 0xca, way]);
                    add(&mut code, kind, vec![0x66, 0x0f, 0x3a, op, 0xc9, way]);
                    add(&mut code, kind, vec![0x66, 0x0f, 0x3a, op, 0x4e, at, way]);
                    let named: &[(u8, u8, Result<u8, u8>)] = if op < 0x0a {
                        &[(1, 0, Ok(2)), (1, 0, Ok(1)), (9, 0, Ok(11)), (1, 0, Err(at + 4))]
                    } else {
                        &[(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (9, 10, Ok(11)), (1, 2, Err(at + 4)), (1, 1, Err(at))]
                    };
                    for &(reg, v, rm) in named {
                        add(&mut code, kind, with(vex3(3, 1, false, op, reg, v, rm), way));
                    }
                }
            }
            // addsubpd, addsubps, haddpd, haddps: xmm1, xmm2; xmm1, xmm1; xmm1,
            // [rsi + 0x10] and [rsi + 0x40]; and behind VEX.
            for (pre, pp, op, kind, at) in [(0x66, 1, 0xd0, 0, 0x10), (0xf2, 3, 0xd0, 1, 0x40), (0x66, 1, 0x7c, 0, 0x20), (0xf2, 3, 0x7c, 1, 0x60)] {
                add(&mut code, kind, vec![pre, 0x0f, op, 0xca]);
                add(&mut code, kind, vec![pre, 0x0f, op, 0xc9]);
                add(&mut code, kind, vec![pre, 0x45, 0x0f, op, 0xca]);
                add(&mut code, kind, vec![pre, 0x0f, op, 0x4e, at]);
                for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(at + 4)), (1, 1, Err(at))] {
                    add(&mut code, kind, vex3(1, pp, false, op, reg, v, rm));
                }
            }
            // packsswb, packuswb, packssdw, packusdw.
            for (map, op) in [(1, 0x63), (1, 0x67), (1, 0x6b), (2, 0x2b)] {
                let legacy = |rest: &[u8], rex: bool| {
                    let mut one = vec![0x66];
                    if rex {
                        one.push(0x45);
                    }
                    one.push(0x0f);
                    if map == 2 {
                        one.push(0x38);
                    }
                    one.push(op);
                    one.extend(rest);
                    one
                };
                add(&mut code, 3, legacy(&[0xca], false));
                add(&mut code, 3, legacy(&[0xc9], false));
                add(&mut code, 3, legacy(&[0xca], true));
                add(&mut code, 3, legacy(&[0x4e, 0x30], false));
                for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(0x33)), (1, 1, Err(0x30))] {
                    add(&mut code, 3, vex3(map, 1, false, op, reg, v, rm));
                }
            }
            // movddup xmm1, xmm2; xmm1, xmm1; xmm1, [rsi + 0x1c]. movsldup and
            // movshdup likewise (from memory at a multiple of 16).
            for (pre, pp, op, at) in [(0xf2, 3, 0x12, 0x1c), (0xf3, 2, 0x12, 0x40), (0xf3, 2, 0x16, 0x50)] {
                add(&mut code, 2, vec![pre, 0x0f, op, 0xca]);
                add(&mut code, 2, vec![pre, 0x0f, op, 0xc9]);
                add(&mut code, 2, vec![pre, 0x45, 0x0f, op, 0xca]);
                add(&mut code, 2, vec![pre, 0x0f, op, 0x4e, at]);
                for (reg, rm) in [(1, Ok(2)), (1, Ok(1)), (9, Ok(11)), (1, Err(at + 3))] {
                    add(&mut code, 2, vex3(1, pp, false, op, reg, 0, rm));
                }
            }
            // movlps, movlpd, movhps, movhpd [rsi + 0x73], xmm1 and xmm9; and
            // behind VEX. Then what is there is read: movups xmm5, [rsi + 0x70].
            for op in [0x13, 0x17] {
                for pre in [None, Some(0x66)] {
                    for rex in [false, true] {
                        let mut one: Vec<u8> = pre.into_iter().collect();
                        if rex {
                            one.push(0x44);
                        }
                        one.extend([0x0f, op, 0x4e, 0x73, 0x0f, 0x10, 0x6e, 0x70]);
                        add(&mut code, 2, one);
                        let mut one = vex3(1, pre.is_some() as u8, false, op, if rex { 9 } else { 1 }, 0, Err(0x73));
                        one.extend([0x0f, 0x10, 0x6e, 0x70]);
                        add(&mut code, 2, one);
                    }
                }
            }
            // Flags made before one of those that test what they made are read
            // after it: cmp eax, ecx; the instruction; sete dl; setb bl.
            for (kind, one) in [
                (1, vec![0x0f, 0x5a, 0xca]),
                (0, vec![0x66, 0x0f, 0x5a, 0xca]),
                (0, vec![0x66, 0x0f, 0x3a, 0x09, 0xca, 9]),
                (1, vec![0x66, 0x0f, 0x3a, 0x08, 0xca, 4]),
                (0, vec![0x66, 0x0f, 0x3a, 0x0b, 0xca, 10]),
                (1, vec![0x66, 0x0f, 0x3a, 0x0a, 0xca, 0]),
                (0, vec![0x66, 0x0f, 0xd0, 0xca]),
                (1, vec![0xf2, 0x0f, 0xd0, 0xca]),
                (0, vec![0x66, 0x0f, 0x7c, 0xca]),
                (1, vec![0xf2, 0x0f, 0x7c, 0xca]),
            ] {
                let mut all = vec![0x39, 0xc8];
                all.extend(one);
                all.extend([0x0f, 0x94, 0xc2, 0x0f, 0x92, 0xc3]);
                add(&mut code, kind, all);
            }
            for check in [true, false] {
                let mut m = guest(&code, &data);
                let mut jit = Jit::new(check, 1).unwrap();
                for seed in [1u64, 40, 77, 103, 2026] {
                    for &(rip, kind) in &programs {
                        assert!(translate(&m, rip, false).is_some(), "at {:#x}", rip - CODE);
                        both(&mut jit, &mut m, rip, &|c| {
                            c.reg[RSI] = DATA;
                            let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                            let mut next = || {
                                x ^= x << 13;
                                x ^= x >> 7;
                                x ^= x << 17;
                                x
                            };
                            (c.reg[RAX], c.reg[crate::cpu::RCX]) = [(1, 1), (1, 2), (2, 1), (0, u64::MAX), (7, 7)][(seed % 5) as usize];
                            for i in 0..32 {
                                for (half, to) in [&mut c.xmm[i], &mut c.ymm[i]].into_iter().enumerate() {
                                    let n = next() as usize;
                                    let at = |j: usize| (i * 3 + half * 5 + j * 7 + seed as usize + n % 4) % 19;
                                    *to = match kind {
                                        0 => doubles[at(0)].to_bits(),
                                        1 => singles[at(0)].to_bits() as u64 | (singles[at(1)].to_bits() as u64) << 32,
                                        3 => telling(n as u64),
                                        _ => n as u64,
                                    };
                                }
                            }
                        });
                    }
                }
                assert!(jit.stats.entered as usize >= programs.len());
            }
            // Not translated: a byte with more than its four bits.
            let mut code = Vec::new();
            let mut starts = Vec::new();
            for way in [0x10u8, 0x88] {
                for op in 0x08..=0x0b {
                    starts.push(CODE + code.len() as u64);
                    code.extend([0x66, 0x0f, 0x3a, op, 0xca, way, 0x0f, 0x05]);
                    starts.push(CODE + code.len() as u64);
                    code.extend(with(vex3(3, 1, false, op, 1, if op < 0x0a { 0 } else { 2 }, Ok(3)), way));
                    code.extend([0x0f, 0x05]);
                }
            }
            // And behind VEX a first source named where there is none.
            for one in [vex3(1, 0, false, 0x5a, 1, 2, Ok(3)), vex3(1, 3, false, 0x12, 1, 2, Ok(3)), vex3(1, 0, false, 0x13, 1, 2, Err(0x70)), with(vex3(3, 1, false, 0x09, 1, 2, Ok(3)), 8)] {
                starts.push(CODE + code.len() as u64);
                code.extend(one);
                code.extend([0x0f, 0x05]);
            }
            // movlps and movhps of two registers are other instructions; movlpd
            // and movhpd of two are none. And hadd and addsub without a prefix,
            // or with F3h, are none.
            for one in [&[0x66, 0x0f, 0x13, 0xca][..], &[0x66, 0x0f, 0x17, 0xca], &[0x0f, 0x13, 0xca], &[0x0f, 0x17, 0xca], &[0x0f, 0x7c, 0xca], &[0x0f, 0xd0, 0xca], &[0xf3, 0x0f, 0x7c, 0xca], &[0xf3, 0x0f, 0xd0, 0xca]] {
                starts.push(CODE + code.len() as u64);
                code.extend(one);
                code.extend([0x0f, 0x05]);
            }
            let m = guest(&code, &data);
            for rip in starts {
                assert!(translate(&m, rip, false).is_none(), "at {:#x}", rip - CODE);
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        // Said outright. cvtps2pd xmm1, xmm2 of 1.5 and -2.5 (and two more that
        // are not read).
        let (c, _) = checked(&[0x0f, 0x5a, 0xca, 0x0f, 0x05], &[], &|c| {
            (c.xmm[4], c.xmm[5]) = (1.5f32.to_bits() as u64 | ((-2.5f32).to_bits() as u64) << 32, u64::MAX);
        });
        assert_eq!([c.xmm[2], c.xmm[3]], [1.5f64.to_bits(), (-2.5f64).to_bits()]);
        // cvtpd2ps xmm1, xmm2 of 1.5 and -2.5: two singles, and the upper half zero.
        let (c, _) = checked(&[0x66, 0x0f, 0x5a, 0xca, 0x0f, 0x05], &[], &|c| {
            (c.xmm[2], c.xmm[3], c.xmm[4], c.xmm[5]) = (7, 7, 1.5f64.to_bits(), (-2.5f64).to_bits());
        });
        assert_eq!([c.xmm[2], c.xmm[3]], [1.5f32.to_bits() as u64 | ((-2.5f32).to_bits() as u64) << 32, 0]);
        // roundsd xmm1, xmm2 of 2.5: to the nearest even 2, down 2, up 3, cut off
        // 2; of -2.5: -2, -3, -2, -2. The upper half is kept. And by way 4 (as
        // MXCSR says, saying when not whole) the flag of what is not exact.
        for (way, of, to) in [(8, 2.5, 2.0), (9, 2.5, 2.0), (10, 2.5, 3.0), (11, 2.5, 2.0), (12, 2.5, 2.0), (8, -2.5, -2.0), (9, -2.5, -3.0), (10, -2.5, -2.0), (11, -2.5, -2.0), (8, 3.5, 4.0), (4, 3.5, 4.0), (4, 7.0, 7.0)] {
            let (c, _) = checked(&[0x66, 0x0f, 0x3a, 0x0b, 0xca, way, 0x0f, 0x05], &[], &|c| {
                (c.xmm[2], c.xmm[3], c.xmm[4], c.xmm[5]) = (7, 9, f64::to_bits(of), 11);
            });
            assert_eq!([c.xmm[2], c.xmm[3]], [f64::to_bits(to), 9], "way {way} of {of}");
            assert_eq!(c.mxcsr & 0x3f, if way == 4 && of != to { 0x20 } else { 0 }, "way {way} of {of}");
        }
        // addsubpd xmm1, xmm2 of (5, 7) and (1, 2): 4 and 9. haddpd: 12 and 3.
        let set = |c: &mut Cpu| (c.xmm[2], c.xmm[3], c.xmm[4], c.xmm[5]) = (5f64.to_bits(), 7f64.to_bits(), 1f64.to_bits(), 2f64.to_bits());
        let (c, _) = checked(&[0x66, 0x0f, 0xd0, 0xca, 0x0f, 0x05], &[], &set);
        assert_eq!([c.xmm[2], c.xmm[3]], [4f64.to_bits(), 9f64.to_bits()]);
        let (c, _) = checked(&[0x66, 0x0f, 0x7c, 0xca, 0x0f, 0x05], &[], &set);
        assert_eq!([c.xmm[2], c.xmm[3]], [12f64.to_bits(), 3f64.to_bits()]);
        // packssdw xmm1, xmm2 of (1, -1, 0x12345, -0x12345) and (7, 0x8000,
        // -0x8001, 0): what does not fit is the largest and the smallest.
        let set = |c: &mut Cpu| (c.xmm[2], c.xmm[3], c.xmm[4], c.xmm[5]) = (0xffff_ffff_0000_0001, 0xfffe_dcbb_0001_2345, 0x0000_8000_0000_0007, 0x0000_0000_ffff_7fff);
        let (c, _) = checked(&[0x66, 0x0f, 0x6b, 0xca, 0x0f, 0x05], &[], &set);
        assert_eq!([c.xmm[2], c.xmm[3]], [0x8000_7fff_ffff_0001, 0x0000_8000_7fff_0007]);
        // packusdw: below nothing is nothing, above the largest the largest.
        let (c, _) = checked(&[0x66, 0x0f, 0x38, 0x2b, 0xca, 0x0f, 0x05], &[], &set);
        assert_eq!([c.xmm[2], c.xmm[3]], [0x0000_ffff_0000_0001, 0x0000_0000_8000_0007]);
        // movddup xmm1, xmm2; movsldup; movshdup.
        let set = |c: &mut Cpu| (c.xmm[2], c.xmm[3], c.xmm[4], c.xmm[5]) = (1, 2, 0x2222_2222_1111_1111, 0x4444_4444_3333_3333);
        let (c, _) = checked(&[0xf2, 0x0f, 0x12, 0xca, 0x0f, 0x05], &[], &set);
        assert_eq!([c.xmm[2], c.xmm[3]], [0x2222_2222_1111_1111; 2]);
        let (c, _) = checked(&[0xf3, 0x0f, 0x12, 0xca, 0x0f, 0x05], &[], &set);
        assert_eq!([c.xmm[2], c.xmm[3]], [0x1111_1111_1111_1111, 0x3333_3333_3333_3333]);
        let (c, _) = checked(&[0xf3, 0x0f, 0x16, 0xca, 0x0f, 0x05], &[], &set);
        assert_eq!([c.xmm[2], c.xmm[3]], [0x2222_2222_2222_2222, 0x4444_4444_4444_4444]);
        // movhps [rsi + 8], xmm1: the upper half, and nothing beside it.
        let (_, m) = checked(&[0x0f, 0x17, 0x4e, 0x08, 0x0f, 0x05], &[0xee; 24], &|c| (c.reg[RSI], c.xmm[2], c.xmm[3]) = (DATA, 5, 0x0807_0605_0403_0201));
        let mut got = [0; 24];
        m.read_bytes(DATA, &mut got).unwrap();
        assert_eq!(got[..8], [0xee; 8]);
        assert_eq!(got[8..16], [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(got[16..], [0xee; 8]);
        // Each that reads or writes memory, at memory neither the guest nor the
        // host has: the fault is the guest's at the instruction, the registers
        // as they were. cvtps2pd, cvtpd2ps, roundpd, roundsd, addsubpd, haddps,
        // packssdw, packusdw, movddup, movsldup, movshdup xmm1, [rsi]; movlps,
        // movhps, movhpd [rsi], xmm1; vroundss, vaddsubps, vpackuswb.
        let at = DATA + 16384;
        let cases: [(&[u8], Access); 17] = [
            (&[0x0f, 0x5a, 0x0e], Access::Read),
            (&[0x66, 0x0f, 0x5a, 0x0e], Access::Read),
            (&[0x66, 0x0f, 0x3a, 0x09, 0x0e, 9], Access::Read),
            (&[0x66, 0x0f, 0x3a, 0x0b, 0x0e, 4], Access::Read),
            (&[0x66, 0x0f, 0xd0, 0x0e], Access::Read),
            (&[0xf2, 0x0f, 0x7c, 0x0e], Access::Read),
            (&[0x66, 0x0f, 0x6b, 0x0e], Access::Read),
            (&[0x66, 0x0f, 0x38, 0x2b, 0x0e], Access::Read),
            (&[0xf2, 0x0f, 0x12, 0x0e], Access::Read),
            (&[0xf3, 0x0f, 0x12, 0x0e], Access::Read),
            (&[0xf3, 0x0f, 0x16, 0x0e], Access::Read),
            (&[0x0f, 0x13, 0x0e], Access::Write),
            (&[0x0f, 0x17, 0x0e], Access::Write),
            (&[0x66, 0x0f, 0x17, 0x0e], Access::Write),
            (&[0xc4, 0xe3, 0x69, 0x0a, 0x0e, 8], Access::Read),
            (&[0xc5, 0xeb, 0xd0, 0x0e], Access::Read),
            (&[0xc5, 0xe9, 0x67, 0x0e], Access::Read),
        ];
        for (one, access) in cases {
            let mut code = one.to_vec();
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = at;
                (c.xmm[2], c.xmm[3], c.xmm[4], c.ymm[2]) = (1, 2, 3, 4);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(at, access)), "{one:02x?}");
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.xmm[4], c.ymm[2]), (CODE, 1, 2, 3, 4), "{one:02x?}");
                assert_eq!(jit.stats.faults, 1, "{one:02x?}: the block ran into it");
            }
        }
        // No more of memory is read or written than the instruction's: at the
        // last bytes that are there. cvtps2pd, movddup, roundsd xmm1, [rsi];
        // roundss xmm1, [rsi + 4]; movlps, movhpd [rsi], xmm1; vcvtps2pd,
        // vmovddup, vroundsd, vroundss.
        for code in [
            &[0x0f, 0x5a, 0x0e, 0x0f, 0x05][..],
            &[0xf2, 0x0f, 0x12, 0x0e, 0x0f, 0x05],
            &[0x66, 0x0f, 0x3a, 0x0b, 0x0e, 9, 0x0f, 0x05],
            &[0x66, 0x0f, 0x3a, 0x0a, 0x4e, 0x04, 9, 0x0f, 0x05],
            &[0x0f, 0x13, 0x0e, 0x0f, 0x05],
            &[0x66, 0x0f, 0x17, 0x0e, 0x0f, 0x05],
            &[0xc5, 0xf8, 0x5a, 0x0e, 0x0f, 0x05],
            &[0xc5, 0xfb, 0x12, 0x0e, 0x0f, 0x05],
            &[0xc4, 0xe3, 0x69, 0x0b, 0x0e, 9, 0x0f, 0x05],
            &[0xc4, 0xe3, 0x69, 0x0a, 0x4e, 0x04, 9, 0x0f, 0x05],
        ] {
            // (To the end of a page of the host's, which may be of 16384 bytes:
            // what is past it is neither the guest's nor the host's.)
            let mut m = guest(code, &[0; 4096]);
            m.map(DATA + 4096, 12288, R | W).unwrap();
            m.write_bytes(DATA + 16368, &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0, 0, 0xc0, 0x3f, 0, 0, 0x20, 0x40]).unwrap();
            let mut jit = Jit::new(false, 1).unwrap();
            let c = both(&mut jit, &mut m, CODE, &|c| (c.reg[RSI], c.xmm[2], c.xmm[3]) = (DATA + 16376, 3, 4));
            assert_eq!(c.rip, CODE + code.len() as u64, "{code:02x?}");
            assert_eq!(jit.stats.faults, 0, "{code:02x?}");
            assert!(jit.stats.entered >= 1, "{code:02x?}");
        }
        // roundpd xmm1, [rsi + 8], 9 and packssdw xmm1, [rsi + 8]: not at a
        // multiple of 16, the interpreter's general protection fault; behind VEX
        // no fault. movddup xmm1, [rsi + 4] reads 8 bytes from anywhere.
        for (code, faults) in [
            (&[0x66, 0x0f, 0x3a, 0x09, 0x4e, 0x08, 9, 0x0f, 0x05][..], true),
            (&[0x66, 0x0f, 0x6b, 0x4e, 0x08, 0x0f, 0x05][..], true),
            (&[0xf3, 0x0f, 0x12, 0x4e, 0x08, 0x0f, 0x05][..], true),
            (&[0xc4, 0xe3, 0x79, 0x09, 0x4e, 0x08, 9, 0x0f, 0x05][..], false),
            (&[0xc5, 0xf1, 0x6b, 0x4e, 0x08, 0x0f, 0x05][..], false),
            (&[0xf2, 0x0f, 0x12, 0x4e, 0x04, 0x0f, 0x05][..], false),
        ] {
            let mut m = guest(code, &[0; 64]);
            let mut jit = Jit::new(false, 1).unwrap();
            let mut c = Cpu::new(CODE, DATA + 4096);
            c.reg[RSI] = DATA;
            let event = jit.run(&mut c, &mut m);
            assert_eq!(matches!(event, Event::Syscall), !faults, "{code:02x?}");
            assert_eq!(c.rip == CODE, faults, "{code:02x?}");
        }
    }

    #[test]
    fn the_sorts_compares_masks_counts_and_blends() {
        // R269. POPCNT; MOVMSKPS and MOVMSKPD of 128 bits and of 256; the compares
        // of floats behind VEX in all 32 kinds, packed of 128 and 256 bits and of
        // one number, on numbers, zeros of both signs, infinities and what is not
        // a number; BLENDPS, BLENDPD and VPBLENDD by a byte; VPERMILPS by a byte.
        // Held to the interpreter, as an Ivy Bridge and as a Haswell.
        use crate::cpu::RCX;
        use crate::jit::translate::translate;
        let doubles = [1.0f64, -1.0, f64::NAN, 1.0, 0.0, -0.0, f64::INFINITY, 2.5, -f64::NAN, 1.0, f64::NEG_INFINITY];
        let singles = [1.0f32, f32::NAN, -0.0, 0.0, 3.0, 1.0, f32::INFINITY, -f32::NAN, 1.0, -2.0, 3.0];
        let mut data = Vec::new();
        for i in 0..4 {
            data.extend(doubles[(i * 3 + 2) % 11].to_le_bytes());
        }
        for i in 0..8 {
            data.extend(singles[(i * 3 + 1) % 11].to_le_bytes());
        }
        let with = |mut code: Vec<u8>, byte: u8| {
            code.push(byte);
            code
        };
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            let mut code = Vec::new();
            // Each program: where it begins, and whether its registers hold
            // doubles, singles, or anything.
            let mut programs = Vec::new();
            let mut add = |code: &mut Vec<u8>, kind: u8, one: Vec<u8>| {
                programs.push((CODE + code.len() as u64, kind));
                code.extend(one);
                code.extend([0x0f, 0x05]);
            };
            // popcnt eax, ecx; rax, rcx; r9, [rsi + 8]; eax, eax; ecx, [rsi + 3]:
            // each with sete dl and setb bl after it.
            for one in [&[0xf3, 0x0f, 0xb8, 0xc1][..], &[0xf3, 0x48, 0x0f, 0xb8, 0xc1], &[0xf3, 0x4c, 0x0f, 0xb8, 0x4e, 0x08], &[0xf3, 0x0f, 0xb8, 0xc0], &[0xf3, 0x0f, 0xb8, 0x4e, 0x03]] {
                let mut one = one.to_vec();
                one.extend([0x0f, 0x94, 0xc2, 0x0f, 0x92, 0xc3]);
                add(&mut code, 2, one);
            }
            // movmskps eax, xmm1; movmskpd eax, xmm1; movmskpd r9d, xmm10; and
            // behind VEX of 128 and 256 bits.
            add(&mut code, 1, vec![0x0f, 0x50, 0xc1]);
            add(&mut code, 0, vec![0x66, 0x0f, 0x50, 0xc1]);
            add(&mut code, 0, vec![0x66, 0x45, 0x0f, 0x50, 0xca]);
            for long in [false, true] {
                for (pp, kind) in [(0, 1), (1, 0)] {
                    add(&mut code, kind, vex3(1, pp, long, 0x50, 0, 0, Ok(1)));
                    add(&mut code, kind, vex3(1, pp, long, 0x50, 9, 0, Ok(12)));
                    add(&mut code, 2, vex3(1, pp, long, 0x50, 3, 0, Ok(2)));
                }
            }
            for byte in 0..32 {
                for (pp, kind) in [(0, 1), (1, 0)] {
                    for long in [false, true] {
                        for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (9, 10, Ok(11)), (1, 2, Err(32 * (1 - pp))), (1, 1, Err(32 * (1 - pp)))] {
                            add(&mut code, kind, with(vex3(1, pp, long, 0xc2, reg, v, rm), byte));
                        }
                    }
                }
                for (pp, kind) in [(2, 1), (3, 0)] {
                    for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Err(32 * (3 - pp)))] {
                        add(&mut code, kind, with(vex3(1, pp, false, 0xc2, reg, v, rm), byte));
                    }
                }
            }
            // blendps xmm0, xmm1; blendpd xmm0, [rsi]; and behind VEX.
            for byte in [0x00, 0x01, 0x02, 0x04, 0x08, 0x0f, 0xf0, 0xa5, 0x5a, 0x37, 0xc8, 0xff, 0x0b, 0xd0] {
                add(&mut code, 2, vec![0x66, 0x0f, 0x3a, 0x0c, 0xc1, byte]);
                add(&mut code, 2, vec![0x66, 0x0f, 0x3a, 0x0d, 0x06, byte]);
                for op in if haswell { vec![0x0c, 0x0d, 0x02] } else { vec![0x0c, 0x0d] } {
                    for long in [false, true] {
                        for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (9, 10, Ok(11)), (1, 2, Err(8)), (1, 1, Err(5))] {
                            add(&mut code, 2, with(vex3(3, 1, long, op, reg, v, rm), byte));
                        }
                    }
                }
            }
            for byte in [0x00, 0x1b, 0xe4, 0x4e, 0xb1, 0xff, 0x93] {
                for long in [false, true] {
                    for (reg, rm) in [(1, Ok(2)), (1, Ok(1)), (9, Ok(11)), (1, Err(8))] {
                        add(&mut code, 2, with(vex3(3, 1, long, 0x04, reg, 0, rm), byte));
                    }
                }
            }
            for check in [true, false] {
                let mut m = guest(&code, &data);
                let mut jit = Jit::new(check, 1).unwrap();
                for seed in [1u64, 40, 77] {
                    for &(rip, kind) in &programs {
                        assert!(translate(&m, rip, false).is_some(), "at {:#x}", rip - CODE);
                        both(&mut jit, &mut m, rip, &|c| {
                            c.reg[RSI] = DATA;
                            let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                            let mut next = || {
                                x ^= x << 13;
                                x ^= x >> 7;
                                x ^= x << 17;
                                x
                            };
                            c.reg[RCX] = [0, 1, u64::MAX, 0xffff_ffff_0000_0000, next()][(seed % 5) as usize];
                            c.reg[RAX] = [0xffff_ffff_0000_0000, 0, next()][(seed % 3) as usize];
                            for i in 0..32 {
                                for (half, to) in [&mut c.xmm[i], &mut c.ymm[i]].into_iter().enumerate() {
                                    let n = next() as usize;
                                    let at = |j: usize| (i * 3 + half * 5 + j * 7 + seed as usize + n % 2) % 11;
                                    *to = match kind {
                                        0 => doubles[at(0)].to_bits(),
                                        1 => singles[at(0)].to_bits() as u64 | (singles[at(1)].to_bits() as u64) << 32,
                                        _ => n as u64,
                                    };
                                }
                            }
                        });
                    }
                }
                assert!(jit.stats.entered as usize >= programs.len());
            }
        }
        // Said outright. popcnt eax, ecx of 0xf0f1 with bits above the 32: 9, and
        // of nothing: 0 with ZF, which sete says.
        let code = [0xf3, 0x0f, 0xb8, 0xc1, 0x0f, 0x94, 0xc2, 0x0f, 0x05];
        let (c, _) = checked(&code, &[], &|c| (c.reg[RCX], c.reg[RDX]) = (0xffff_ffff_0000_f0f1, 0));
        assert_eq!((c.reg[RAX], c.reg[RDX]), (9, 0));
        let (c, _) = checked(&code, &[], &|c| (c.reg[RCX], c.reg[RDX]) = (0xffff_ffff_0000_0000, 0));
        assert_eq!((c.reg[RAX], c.reg[RDX]), (0, 1));
        // vmovmskpd eax, ymm1 of signs set in the first and the last: 1001b.
        let mut code = vex3(1, 1, true, 0x50, 0, 0, Ok(1));
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.reg[RAX]) = (1 << 63, 5, 7, 1 << 63, u64::MAX));
        assert_eq!(c.reg[RAX], 0b1001);
        // vmovmskps eax, ymm1: the second, the fifth and the eighth.
        let mut code = vex3(1, 0, true, 0x50, 0, 0, Ok(1));
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]) = (1 << 63, 5, 1 << 31, 1 << 63));
        assert_eq!(c.reg[RAX], 0b1001_0010);
        // vcmppd ymm1, ymm2, ymm3, 0x1d (the first not less than the second, and
        // both numbers): 2 and 1, 1 and 1, 1 and 2, a half and 1. (With what is not
        // a number it is the interpreter's.)
        let mut code = with(vex3(1, 1, true, 0xc2, 1, 2, Ok(3)), 0x1d);
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (2f64.to_bits(), 1f64.to_bits(), 1f64.to_bits(), 0.5f64.to_bits());
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (1f64.to_bits(), 1f64.to_bits(), 2f64.to_bits(), 1f64.to_bits());
        });
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], [u64::MAX, u64::MAX, 0, 0]);
        // vblendpd ymm1, ymm2, ymm3, 0b0110; vpermilps xmm1, xmm2, 0x1b.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let mut code = with(vex3(3, 1, true, 0x0d, 1, 2, Ok(3)), 0b0110);
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (1, 2, 3, 4);
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (11, 12, 13, 14);
        });
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], [1, 12, 13, 4]);
        let mut code = with(vex3(3, 1, false, 0x04, 1, 0, Ok(2)), 0x1b);
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| (c.xmm[4], c.xmm[5], c.ymm[2]) = (0x2_0000_0001, 0x4_0000_0003, 9));
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2]], [0x3_0000_0004, 0x1_0000_0002, 0]);

        // What begins no block. VPBLENDD as an Ivy Bridge. To neither: 0F B8h
        // without F3h, POPCNT of 16 bits and of RSP; MOVMSKPS of memory; the legacy
        // compare with a kind past the eighth, and one behind VEX past the 32nd;
        // VPBLENDD without VEX or with W; VPERMILPS by a byte with W or with a
        // first source named.
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        let w = |mut code: Vec<u8>| {
            code[2] |= 0x80;
            code
        };
        let neither = [
            vec![0x0f, 0xb8, 0xc1],
            vec![0x66, 0xf3, 0x0f, 0xb8, 0xc1],
            vec![0xf3, 0x0f, 0xb8, 0xe1],
            vec![0xf3, 0x0f, 0xb8, 0xc4],
            vec![0x0f, 0x50, 0x06],
            vec![0x0f, 0xc2, 0xc1, 0x08],
            with(vex3(1, 1, true, 0xc2, 1, 2, Ok(3)), 0x20),
            vec![0x66, 0x0f, 0x3a, 0x02, 0xc1, 0x05],
            w(with(vex3(3, 1, true, 0x02, 1, 2, Ok(3)), 0x05)),
            w(with(vex3(3, 1, true, 0x04, 1, 0, Ok(2)), 0x1b)),
            with(vex3(3, 1, true, 0x04, 1, 3, Ok(2)), 0x1b),
        ];
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            assert_eq!(begun(&with(vex3(3, 1, true, 0x02, 1, 2, Ok(3)), 0x05)), haswell);
            assert_eq!(begun(&with(vex3(3, 1, false, 0x02, 1, 2, Ok(3)), 0x05)), haswell);
            assert!(begun(&with(vex3(3, 1, true, 0x04, 1, 0, Ok(2)), 0x1b)));
            assert!(begun(&with(vex3(1, 1, true, 0xc2, 1, 2, Ok(3)), 0x1f)));
            assert!(begun(&vex3(1, 0, true, 0x50, 0, 0, Ok(1))));
            assert!(begun(&[0xf3, 0x0f, 0xb8, 0xc1]));
            for code in &neither {
                assert!(!begun(code), "{code:02x?}");
            }
        }
        // Each that reads memory, at memory the guest has not: the fault is the
        // guest's at the instruction, the registers and their upper halves as they
        // were.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        for one in [
            with(vex3(1, 1, true, 0xc2, 1, 2, Err(0)), 0x1d),
            with(vex3(1, 0, true, 0xc2, 1, 1, Err(0)), 0x03),
            with(vex3(3, 1, true, 0x0d, 1, 2, Err(0)), 0x06),
            with(vex3(3, 1, true, 0x02, 1, 1, Err(0)), 0xa5),
            with(vex3(3, 1, true, 0x04, 1, 0, Err(0)), 0x1b),
            vec![0xf3, 0x48, 0x0f, 0xb8, 0x46, 0x00],
        ] {
            let mut code = one.clone();
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = DATA + 16384;
                (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4], c.reg[RAX]) = (1, 2, 3, 4, 5, 6, 7);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(c.reg[RSI], Access::Read)), "{one:02x?}");
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4], c.reg[RAX]), (CODE, 1, 2, 3, 4, 5, 6, 7), "{one:02x?}");
                assert_eq!(jit.stats.faults, 1, "{one:02x?}: the block ran into it");
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn permutes_across_the_halves() {
        // R268. VPERMD and VPERMPS by a register's numbers, VPERMQ and VPERMPD by
        // a byte, as a Haswell: registers every way they can be one, the source in
        // memory at any address, numbers with every three bits and bits above
        // them, bytes that pick every element for every place. Held to the
        // interpreter.
        use crate::jit::translate::translate;
        let data: Vec<u8> = (0..64u8).map(|i| 0x35 ^ i.wrapping_mul(29)).collect();
        let wide = |op: u8, reg: u8, v: u8, rm: Result<u8, u8>, byte: u8| {
            let mut code = vex3(3, 1, true, op, reg, v, rm);
            code[2] |= 0x80;
            code.push(byte);
            code
        };
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for op in [0x36, 0x16] {
            for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (15, 8, Ok(15)), (1, 2, Err(8)), (1, 1, Err(5)), (12, 3, Err(31))] {
                programs.push(CODE + code.len() as u64);
                code.extend(vex3(2, 1, true, op, reg, v, rm));
                code.extend([0x0f, 0x05]);
            }
        }
        for op in [0x00, 0x01] {
            for byte in [0x00, 0x1b, 0xe4, 0x4e, 0xb1, 0xff, 0x93, 0x6c, 0x55, 0xaa, 0x27, 0xd8] {
                for (reg, rm) in [(1, Ok(2)), (1, Ok(1)), (9, Ok(11)), (1, Err(8)), (12, Err(3))] {
                    programs.push(CODE + code.len() as u64);
                    code.extend(wide(op, reg, 0, rm, byte));
                    code.extend([0x0f, 0x05]);
                }
            }
        }
        for check in [true, false] {
            let mut m = guest(&code, &data);
            let mut jit = Jit::new(check, 1).unwrap();
            for seed in [1u64, 40, 77, 123] {
                for &rip in &programs {
                    assert_eq!(translate(&m, rip, false).map(|b| b.starts.len()), Some(1), "at {:#x}", rip - CODE);
                    both(&mut jit, &mut m, rip, &|c| {
                        c.reg[RSI] = DATA;
                        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                        for i in 0..32 {
                            for half in [&mut c.xmm[i], &mut c.ymm[i]] {
                                x ^= x << 13;
                                x ^= x >> 7;
                                x ^= x << 17;
                                *half = x;
                            }
                        }
                    });
                }
            }
            assert!(jit.stats.entered as usize >= programs.len());
        }
        // Said outright. vpermd ymm1, ymm2, ymm3 with the numbers 7 down to 0 (and
        // bits above the three) turns the eight around; vpermq ymm1, ymm2, 0x1b
        // the four.
        let mut code = vex3(2, 1, true, 0x36, 1, 2, Ok(3));
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (0x6_ffff_fff7, 0xf4_0000_0005, 0x8000_0002_0000_0003, 0x8_0000_0001);
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (0x11_0000_0010, 0x13_0000_0012, 0x15_0000_0014, 0x17_0000_0016);
        });
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], [0x16_0000_0017, 0x14_0000_0015, 0x12_0000_0013, 0x10_0000_0011]);
        assert_eq!(c.in_use, 6);
        let mut code = wide(0x00, 1, 0, Ok(2), 0x1b);
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (10, 11, 12, 13));
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], [13, 12, 11, 10]);
        assert_eq!(c.in_use, 6);

        // What begins no block: any of them as an Ivy Bridge; to neither, of 128
        // bits, the two by a register with W, the two by a byte without it or with
        // a first source named.
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        let haswells = [vex3(2, 1, true, 0x36, 1, 2, Ok(3)), vex3(2, 1, true, 0x16, 1, 2, Err(0)), wide(0x00, 1, 0, Ok(2), 0x1b), wide(0x01, 1, 0, Err(0), 0x1b)];
        let with_w = |op: u8| {
            let mut code = vex3(2, 1, true, op, 1, 2, Ok(3));
            code[2] |= 0x80;
            code
        };
        let without_w = |op: u8| {
            let mut code = vex3(3, 1, true, op, 1, 0, Ok(2));
            code.push(0x1b);
            code
        };
        let short = |op: u8| {
            let mut code = wide(op, 1, 0, Ok(2), 0x1b);
            code[2] &= !4;
            code
        };
        let neither = [
            vex3(2, 1, false, 0x36, 1, 2, Ok(3)),
            vex3(2, 1, false, 0x16, 1, 2, Ok(3)),
            with_w(0x36),
            with_w(0x16),
            without_w(0x00),
            without_w(0x01),
            short(0x00),
            short(0x01),
            wide(0x00, 1, 2, Ok(2), 0x1b),
            wide(0x01, 1, 2, Ok(2), 0x1b),
        ];
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            for code in &haswells {
                assert_eq!(begun(code), haswell, "{code:02x?}");
            }
            for code in &neither {
                assert!(!begun(code), "{code:02x?}");
            }
        }
        // Each at memory the guest has not: the fault is the guest's at the
        // instruction, the registers and their upper halves as they were.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        for one in [vex3(2, 1, true, 0x36, 1, 2, Err(0)), vex3(2, 1, true, 0x16, 1, 1, Err(0)), wide(0x00, 1, 0, Err(0), 0x1b), wide(0x01, 2, 0, Err(0), 0x4e)] {
            let mut code = one.clone();
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = DATA + 16384;
                (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]) = (1, 2, 3, 4, 5, 6);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(c.reg[RSI], Access::Read)), "{one:02x?}");
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]), (CODE, 1, 2, 3, 4, 5, 6), "{one:02x?}");
                assert_eq!(jit.stats.faults, 1, "{one:02x?}: the block ran into it");
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn a_half_to_both_and_pmuludq_of_256_bits() {
        // R262. VBROADCASTF128 as an Ivy Bridge and as a Haswell, VBROADCASTI128
        // and VPMULUDQ of 256 bits as a Haswell: into the lower and the upper
        // eight, from any address; VPMULUDQ of registers every way they can be
        // one, and with the operand in memory. Held to the interpreter.
        use crate::jit::translate::translate;
        let data: Vec<u8> = (0..64u8).map(|i| 0x35 ^ i.wrapping_mul(29)).collect();
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            let mut code = Vec::new();
            let mut programs = Vec::new();
            for op in if haswell { vec![0x1a, 0x5a] } else { vec![0x1a] } {
                for (reg, at) in [(1, 0), (1, 3), (9, 8), (15, 21)] {
                    programs.push(CODE + code.len() as u64);
                    code.extend(vex3(2, 1, true, op, reg, 0, Err(at)));
                    code.extend([0x0f, 0x05]);
                }
            }
            if haswell {
                for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(8)), (1, 1, Err(5))] {
                    programs.push(CODE + code.len() as u64);
                    code.extend(vex3(1, 1, true, 0xf4, reg, v, rm));
                    code.extend([0x0f, 0x05]);
                }
            }
            for check in [true, false] {
                let mut m = guest(&code, &data);
                let mut jit = Jit::new(check, 1).unwrap();
                for seed in [1, 40, 77] {
                    for &rip in &programs {
                        assert_eq!(translate(&m, rip, false).map(|b| b.starts.len()), Some(1), "at {:#x}", rip - CODE);
                        both(&mut jit, &mut m, rip, &|c| {
                            c.reg[RSI] = DATA;
                            for i in 0..32 {
                                c.xmm[i] = telling(i as u64 + seed);
                                c.ymm[i] = telling(i as u64 + seed + 100);
                            }
                        });
                    }
                }
                assert!(jit.stats.entered as usize >= programs.len());
            }
        }
        // Said outright, as a Haswell: vbroadcasti128 ymm1, [rsi + 8] has the 16
        // bytes in both halves; vpmuludq ymm1, ymm2, ymm3 the products of the
        // lower 32 bits of each 64.
        let mut code = vex3(2, 1, true, 0x5a, 1, 0, Err(8));
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &data, &|c| c.reg[RSI] = DATA);
        let half = [u64::from_le_bytes(data[8..16].try_into().unwrap()), u64::from_le_bytes(data[16..24].try_into().unwrap())];
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], [half[0], half[1], half[0], half[1]]);
        assert_eq!(c.in_use, 6);
        let mut code = vex3(1, 1, true, 0xf4, 1, 2, Ok(3));
        code.extend([0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (0x1_0000_0003, u64::MAX, 0xffff_ffff_0000_0000, 0x7_8000_0000);
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (0xffff_ffff_0000_0005, u64::MAX, 9, 0x9_0000_0002);
        });
        assert_eq!([c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]], [15, 0xffff_fffe_0000_0001, 0, 0x1_0000_0000]);

        // What begins no block: VBROADCASTI128 and VPMULUDQ of 256 bits as an Ivy
        // Bridge; to neither, the broadcasts of a register, of 128 bits, with W or
        // with a first source named.
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        let w = |op: u8| {
            let mut code = vexg(2, 1, true, op, 1, 0, Err(0));
            code[2] |= 4;
            code
        };
        let haswells = [vex3(2, 1, true, 0x5a, 1, 0, Err(0)), vex3(1, 1, true, 0xf4, 1, 2, Ok(3))];
        let neither = [
            vex3(2, 1, true, 0x1a, 1, 0, Ok(2)),
            vex3(2, 1, true, 0x5a, 1, 0, Ok(2)),
            vex3(2, 1, false, 0x1a, 1, 0, Err(0)),
            vex3(2, 1, false, 0x5a, 1, 0, Err(0)),
            vex3(2, 1, true, 0x1a, 1, 2, Err(0)),
            vex3(2, 1, true, 0x5a, 1, 2, Err(0)),
            vex3(2, 0, true, 0x5a, 1, 0, Err(0)),
            w(0x1a),
            w(0x5a),
        ];
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            assert!(begun(&vex3(2, 1, true, 0x1a, 1, 0, Err(0))));
            for code in &haswells {
                assert_eq!(begun(code), haswell, "{code:02x?}");
            }
            for code in &neither {
                assert!(!begun(code), "{code:02x?}");
            }
        }
        // Each at memory the guest has not: the fault is the guest's at the
        // instruction, the registers and their upper halves as they were.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        for one in [vex3(2, 1, true, 0x5a, 1, 0, Err(0)), vex3(2, 1, true, 0x1a, 1, 0, Err(0)), vex3(1, 1, true, 0xf4, 1, 2, Err(0)), vex3(1, 1, true, 0xf4, 1, 1, Err(0))] {
            let mut code = one.clone();
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = DATA + 16384;
                (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]) = (1, 2, 3, 4, 5, 6);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(c.reg[RSI], Access::Read)), "{one:02x?}");
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]), (CODE, 1, 2, 3, 4, 5, 6), "{one:02x?}");
                assert_eq!(jit.stats.faults, 1, "{one:02x?}: the block ran into it");
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn of_r258_what_is_a_haswells_what_is_not_translated_and_what_faults() {
        // R258. The FMAs of every element begin a block for a Haswell alone, at
        // 128 bits and at 256, and so does VPBLENDVB of 256 bits; VBLENDVPS and
        // VBLENDVPD of 256 bits for an Ivy Bridge too. To neither: an FMA without
        // 66h, the blends of 256 bits with W.
        use crate::jit::translate::translate;
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        let long = |mut code: Vec<u8>| {
            code[2] |= 4;
            code
        };
        let blend = |op: u8, wide: bool| {
            let mut code = long(vexg(3, 1, wide, op, 1, 2, Ok(3)));
            code.push(0x40);
            code
        };
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            for op in [0x96, 0x97, 0x98, 0x9a, 0x9c, 0x9e, 0xa6, 0xa8, 0xae, 0xb7, 0xb8, 0xbe] {
                for double in [true, false] {
                    let one = vexg(2, 1, double, op, 1, 2, Ok(3));
                    assert_eq!(begun(&one), haswell, "{op:02x}");
                    assert_eq!(begun(&long(one)), haswell, "{op:02x} of 256 bits");
                    assert!(!begun(&vexg(2, 0, double, op, 1, 2, Ok(3))), "{op:02x} without 66h");
                }
            }
            assert!(begun(&blend(0x4a, false)) && begun(&blend(0x4b, false)));
            assert_eq!(begun(&blend(0x4c, false)), haswell);
            for op in [0x4a, 0x4b, 0x4c] {
                assert!(!begun(&blend(op, true)), "{op:02x} with W");
            }
        }
        // Each with its operand at memory the guest has not: the fault is the
        // guest's at the instruction, the registers and their upper halves as
        // they were. vfmadd231pd xmm1, xmm2, [rsi] and ymm; vfmaddsub213ps ymm1,
        // ymm2, [rsi]; vblendvpd ymm1, ymm2, [rsi], ymm3.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let mut blend = long(vexg(3, 1, false, 0x4b, 1, 2, Err(0)));
        blend.push(0x30);
        let cases = [vexg(2, 1, true, 0xb8, 1, 2, Err(0)), long(vexg(2, 1, true, 0xb8, 1, 2, Err(0))), long(vexg(2, 1, false, 0xa6, 1, 2, Err(0))), blend];
        for one in cases {
            let mut code = one.clone();
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = DATA + 16384;
                (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]) = (1, 2, 3, 4, 5, 6);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(c.reg[RSI], Access::Read)), "{one:02x?}");
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]), (CODE, 1, 2, 3, 4, 5, 6), "{one:02x?}");
                assert_eq!(jit.stats.faults, 1, "{one:02x?}: the block ran into it");
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn of_r257_what_is_a_haswells_what_is_not_translated_and_what_faults() {
        // R257. VINSERTF128 and VEXTRACTF128 begin a block for an Ivy Bridge;
        // the shifts and the shuffles of 256 bits, the halves of whole numbers
        // and VPERM2I128 for a Haswell alone. To neither: the halves at 128 bits
        // or with W, VEXTRACTF128 with a first source named, a field of the
        // shifts that is no instruction, a shift of memory, VPSHUFHW of 256 bits,
        // VPSHUFD with a first source named.
        use crate::jit::translate::translate;
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        let avx: [&[u8]; 3] = [&[0xc4, 0xe3, 0x6d, 0x18, 0xcb, 0x01], &[0xc4, 0xe3, 0x7d, 0x19, 0xca, 0x01], &[0xc4, 0xe3, 0x7d, 0x19, 0x0e, 0x01]];
        let haswells: [&[u8]; 9] = [
            &[0xc5, 0xf5, 0x72, 0xd2, 0x03],
            &[0xc5, 0xf5, 0x73, 0xda, 0x03],
            &[0xc5, 0xf5, 0x71, 0xe2, 0x03],
            &[0xc5, 0xfd, 0x70, 0xca, 0x1b],
            &[0xc4, 0xe2, 0x6d, 0x00, 0xcb],
            &[0xc4, 0xe3, 0x6d, 0x0f, 0xcb, 0x04],
            &[0xc4, 0xe3, 0x6d, 0x38, 0xcb, 0x01],
            &[0xc4, 0xe3, 0x7d, 0x39, 0xca, 0x01],
            &[0xc4, 0xe3, 0x6d, 0x46, 0xcb, 0x20],
        ];
        let neither: [&[u8]; 9] = [
            &[0xc4, 0xe3, 0x69, 0x18, 0xcb, 0x01],
            &[0xc4, 0xe3, 0x79, 0x19, 0xca, 0x01],
            &[0xc4, 0xe3, 0x69, 0x38, 0xcb, 0x01],
            &[0xc4, 0xe3, 0xed, 0x38, 0xcb, 0x01],
            &[0xc4, 0xe3, 0x6d, 0x19, 0xca, 0x01],
            &[0xc5, 0xf5, 0x72, 0xca, 0x03],
            &[0xc5, 0xf5, 0x72, 0x16, 0x03],
            &[0xc5, 0xfe, 0x70, 0xca, 0x1b],
            &[0xc5, 0xf5, 0x70, 0xca, 0x1b],
        ];
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            for code in avx {
                assert!(begun(code), "{code:02x?}");
            }
            for code in haswells {
                assert_eq!(begun(code), haswell, "{code:02x?}");
            }
            for code in neither {
                assert!(!begun(code), "{code:02x?}");
            }
        }
        // Each that reads memory, at memory the guest has not: the fault is the
        // guest's at the instruction, the registers and their upper halves as they
        // were. vpshufd ymm1, [rsi], 0x1b; vpshufb ymm1, ymm2, [rsi]; vpalignr
        // ymm1, ymm2, [rsi], 4; vinserti128 ymm1, ymm2, [rsi], 1; vinsertf128
        // ymm1, ymm2, [rsi], 0; and the store of vextracti128 [rsi], ymm1, 1.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let cases: [(&[u8], u64, Access); 6] = [
            (&[0xc5, 0xfd, 0x70, 0x0e, 0x1b], 16, Access::Read),
            (&[0xc4, 0xe2, 0x6d, 0x00, 0x0e], 16, Access::Read),
            (&[0xc4, 0xe3, 0x6d, 0x0f, 0x0e, 0x04], 16, Access::Read),
            (&[0xc4, 0xe3, 0x6d, 0x38, 0x0e, 0x01], 0, Access::Read),
            (&[0xc4, 0xe3, 0x6d, 0x18, 0x0e, 0x00], 0, Access::Read),
            (&[0xc4, 0xe3, 0x7d, 0x39, 0x0e, 0x01], 0, Access::Write),
        ];
        for (one, before, access) in cases {
            let mut code = one.to_vec();
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = DATA + 16384 - before;
                (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]) = (1, 2, 3, 4, 5, 6);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(c.reg[RSI], access)), "{one:02x?}");
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]), (CODE, 1, 2, 3, 4, 5, 6), "{one:02x?}");
                assert_eq!(jit.stats.faults, 1, "{one:02x?}: the block ran into it");
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn of_r256_what_is_an_ivy_bridges_what_is_not_translated_and_what_faults() {
        // R256. AVX's own of 256 bits begin a block for an Ivy Bridge: the moves,
        // VZEROUPPER, the logic of floats, the arithmetic, the permutes, the
        // broadcasts from memory. Those of whole numbers do not, nor the broadcasts
        // from a register; and to either CPU not the comparisons of 256 bits, a
        // scalar one that says 256, VPERMILPD of 128 bits or with a first source
        // named, VPERM2F128 of 128 bits, VBROADCASTSS of 128 bits. (VPERM2I128
        // is a Haswell's since R257.)
        use crate::jit::translate::translate;
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        let avx: [&[u8]; 9] = [
            &[0xc5, 0xfd, 0x28, 0xca],
            &[0xc5, 0xfc, 0x11, 0x0e],
            &[0xc5, 0xf8, 0x77],
            &[0xc5, 0xed, 0x57, 0xcb],
            &[0xc5, 0xec, 0x58, 0xcb],
            &[0xc5, 0xfd, 0x51, 0xca],
            &[0xc4, 0xe3, 0x7d, 0x05, 0xca, 0x01],
            &[0xc4, 0xe3, 0x6d, 0x06, 0xcb, 0x20],
            &[0xc4, 0xe2, 0x7d, 0x19, 0x0e],
        ];
        let haswells: [&[u8]; 5] =
            [&[0xc5, 0xed, 0xef, 0xcb], &[0xc5, 0xed, 0xfe, 0xcb], &[0xc4, 0xe2, 0x7d, 0x18, 0xca], &[0xc4, 0xe2, 0x7d, 0x19, 0xca], &[0xc4, 0xe3, 0x6d, 0x46, 0xcb, 0x20]];
        // (A comparison of 256 bits was among these until R269.)
        let neither: [&[u8]; 6] = [
            &[0xc5, 0xef, 0x59, 0xcb],
            &[0xc4, 0xe3, 0x79, 0x05, 0xca, 0x01],
            &[0xc4, 0xe3, 0x6d, 0x05, 0xca, 0x01],
            &[0xc4, 0xe3, 0x69, 0x06, 0xcb, 0x20],
            &[0xc4, 0xe2, 0x79, 0x18, 0x0e],
            &[0xc4, 0xe3, 0xfd, 0x05, 0xca, 0x01],
        ];
        for haswell in [false, true] {
            crate::cpu::HASWELL_HERE.with(|h| h.set(haswell));
            for code in avx {
                assert!(begun(code), "{code:02x?}");
            }
            for code in haswells {
                assert_eq!(begun(code), haswell, "{code:02x?}");
            }
            for code in neither {
                assert!(!begun(code), "{code:02x?}");
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        // Each that reads memory, at memory the guest has not (whose last 16 bytes
        // the host has not either where its pages are of 16 KB; the broadcasts' at
        // memory neither has): the fault is the guest's at the instruction, the
        // registers and their upper halves as they were. vaddpd ymm1, ymm2, [rsi];
        // vminps ymm1, ymm2, [rsi]; vsqrtpd ymm1, [rsi]; vpermilpd ymm1, [rsi], 1;
        // vperm2f128 ymm1, ymm2, [rsi], 0 (which asks for none of the operand);
        // vbroadcastss ymm1, [rsi]; vbroadcastsd ymm1, [rsi].
        let cases: [(&[u8], u64); 7] = [
            (&[0xc5, 0xed, 0x58, 0x0e], 16),
            (&[0xc5, 0xec, 0x5d, 0x0e], 16),
            (&[0xc5, 0xfd, 0x51, 0x0e], 16),
            (&[0xc4, 0xe3, 0x7d, 0x05, 0x0e, 0x01], 16),
            (&[0xc4, 0xe3, 0x6d, 0x06, 0x0e, 0x00], 16),
            (&[0xc4, 0xe2, 0x7d, 0x18, 0x0e], 0),
            (&[0xc4, 0xe2, 0x7d, 0x19, 0x0e], 0),
        ];
        for (one, before) in cases {
            let mut code = one.to_vec();
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = DATA + 16384 - before;
                (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]) = (1, 2, 3, 4, 5, 6);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(c.reg[RSI], Access::Read)), "{one:02x?}");
                // (The marks are the interpreter's, which the fault is left to: it
                // marks before it reads.)
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3], c.xmm[4], c.ymm[4]), (CODE, 1, 2, 3, 4, 5, 6), "{one:02x?}");
                assert_eq!(jit.stats.faults, 1, "{one:02x?}: the block ran into it");
            }
        }
    }

    #[test]
    fn of_r255_what_is_not_translated_and_what_faults() {
        // R255. The packed comparisons of 256 bits, the packed conversions and a packed
        // square root behind VEX that names a first source begin no block. Each of
        // the packed that reads memory, at memory neither the guest nor the host
        // has: the fault is the guest's at the instruction, the registers as they
        // were. And a legacy one whose operand is not at a multiple of 16 is the
        // interpreter's, which has x86's fault for it.
        use crate::jit::translate::translate;
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        assert!(begun(&[0x66, 0x0f, 0x58, 0xca]));
        assert!(begun(&[0x0f, 0x51, 0xca]));
        assert!(begun(&[0xc5, 0xe9, 0x59, 0xcb]));
        assert!(begun(&[0xc5, 0xf8, 0x51, 0xca]));
        // (Those of 256 bits are translated since R256, and the comparisons
        // since R269, but for a scalar one that says 256.)
        // (CVTPS2PD is translated since R272, CVTDQ2PS and CVTPS2DQ since R282;
        // CVTPD2DQ and CVTDQ2PD are not.)
        let not: [&[u8]; 4] = [&[0xc5, 0xef, 0x58, 0xcb], &[0xc5, 0xe9, 0x51, 0xca], &[0xf2, 0x0f, 0xe6, 0xca], &[0xf3, 0x0f, 0xe6, 0xca]];
        for code in not {
            assert!(!begun(code), "{code:02x?}");
        }
        let at = DATA + 16384;
        // addpd xmm1, [rsi]; sqrtps xmm1, [rsi]; minpd xmm1, [rsi]; cmpps xmm1,
        // [rsi], 2; vmulps xmm1, xmm2, [rsi]; vdivpd xmm1, xmm2, [rsi]
        let cases: [&[u8]; 6] = [
            &[0x66, 0x0f, 0x58, 0x0e],
            &[0x0f, 0x51, 0x0e],
            &[0x66, 0x0f, 0x5d, 0x0e],
            &[0x0f, 0xc2, 0x0e, 2],
            &[0xc5, 0xe8, 0x59, 0x0e],
            &[0xc5, 0xe9, 0x5e, 0x0e],
        ];
        for one in cases {
            let mut code = one.to_vec();
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = at;
                (c.xmm[2], c.xmm[3], c.xmm[4], c.ymm[2]) = (1, 2, 3, 4);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(at, Access::Read)), "{one:02x?}");
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.xmm[4], c.ymm[2]), (CODE, 1, 2, 3, 4), "{one:02x?}");
                assert_eq!(jit.stats.faults, 1, "{one:02x?}: the block ran into it");
            }
        }
        // mulpd xmm1, [rsi+8]: the interpreter's general protection fault, and the
        // same behind VEX is no fault.
        for (code, faults) in [(&[0x66, 0x0f, 0x59, 0x4e, 0x08, 0x0f, 0x05][..], true), (&[0xc5, 0xf1, 0x59, 0x4e, 0x08, 0x0f, 0x05][..], false)] {
            let mut m = guest(code, &[0; 64]);
            let mut jit = Jit::new(false, 1).unwrap();
            let mut c = Cpu::new(CODE, DATA + 4096);
            c.reg[RSI] = DATA;
            let event = jit.run(&mut c, &mut m);
            assert_eq!(matches!(event, Event::Syscall), !faults, "{code:02x?}");
            assert_eq!(c.rip == CODE, faults, "{code:02x?}");
        }
    }

    #[test]
    fn of_r249_what_is_not_translated_and_what_faults() {
        // R249. LDMXCSR, STMXCSR's field with a register, a packed comparison past
        // the eight (the packed eight are translated since R255), the 24 more behind VEX and the legacy three's
        // opcodes behind VEX begin no block. Each that reads or writes memory, at
        // memory neither the guest nor the host has: the fault is the guest's at
        // the instruction, the registers as they were.
        use crate::jit::translate::translate;
        let begun = |code: &[u8]| translate(&guest(code, &[]), CODE, false).is_some();
        assert!(begun(&[0x0f, 0xae, 0x5e, 0x08]));
        assert!(begun(&[0xf2, 0x0f, 0xc2, 0xca, 7]));
        assert!(begun(&[0xc4, 0xe3, 0x69, 0x4b, 0xcb, 0x40]));
        // (VBLENDVPD of 256 bits was here until R258, which has it; the
        // comparison behind VEX of a kind past the eighth until R269.)
        let not: [&[u8]; 7] = [
            &[0x0f, 0xae, 0x56, 0x08],
            &[0xc5, 0xf8, 0xae, 0x56, 0x08],
            &[0x0f, 0xae, 0xd8],
            &[0x66, 0x0f, 0xae, 0x5e, 0x08],
            &[0x66, 0x0f, 0xc2, 0xca, 8],
            &[0xf2, 0x0f, 0xc2, 0xca, 8],
            &[0xc4, 0xe2, 0x69, 0x15, 0xcb],
        ];
        for code in not {
            assert!(!begun(code), "{code:02x?}");
        }
        let at = DATA + 16384;
        // stmxcsr [rsi]; vstmxcsr [rsi]; cmpsd xmm1, [rsi], 1; vcmpss xmm1, xmm2,
        // [rsi], 2; blendvpd xmm1, [rsi]; vpblendvb xmm1, xmm2, [rsi], xmm4
        let cases: [(&[u8], Access); 6] = [
            (&[0x0f, 0xae, 0x1e], Access::Write),
            (&[0xc5, 0xf8, 0xae, 0x1e], Access::Write),
            (&[0xf2, 0x0f, 0xc2, 0x0e, 1], Access::Read),
            (&[0xc5, 0xea, 0xc2, 0x0e, 2], Access::Read),
            (&[0x66, 0x0f, 0x38, 0x15, 0x0e], Access::Read),
            (&[0xc4, 0xe3, 0x69, 0x4c, 0x0e, 0x40], Access::Read),
        ];
        for (one, access) in cases {
            let mut code = one.to_vec();
            code.extend([0x0f, 0x05]);
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = at;
                (c.xmm[2], c.xmm[3], c.xmm[4], c.ymm[2]) = (1, 2, 3, 4);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(at, access)), "{one:02x?}");
                assert_eq!((c.rip, c.xmm[2], c.xmm[3], c.xmm[4], c.ymm[2]), (CODE, 1, 2, 3, 4), "{one:02x?}");
                assert_eq!(jit.stats.faults, 1, "{one:02x?}: the block ran into it");
            }
        }
    }

    #[test]
    fn moves_of_256_bits_as_a_haswell() {
        // R241. vmovdqu ymm0, [rsi]; vmovdqa ymm1, ymm0; vmovdqu [rsi+32], ymm1;
        // vmovups ymm9, [rsi+1]; vmovaps [rsi+64], ymm9; vmovdqa ymm2, ymm9 (the
        // store's opcode); vmovupd [rsi+97], ymm2; vmovapd ymm12, [rsi+64]; syscall.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        use crate::jit::translate::translate;
        let moves = [
            0xc5, 0xfe, 0x6f, 0x06, 0xc5, 0xfd, 0x6f, 0xc8, 0xc5, 0xfe, 0x7f, 0x4e, 0x20, 0xc5, 0x7c, 0x10, 0x4e, 0x01, 0xc5, 0x7c, 0x29, 0x4e, 0x40,
            0xc5, 0x7d, 0x7f, 0xca, 0xc5, 0xfd, 0x11, 0x56, 0x61, 0xc5, 0x7d, 0x28, 0x66, 0x40,
        ];
        let data: Vec<u8> = (0..160u8).map(|i| i.wrapping_mul(37) ^ 0x5a).collect();
        let word = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        let set = |c: &mut Cpu| {
            c.reg[RSI] = DATA;
            c.ymm = [0x1111_2222_3333_4444; 32];
            c.xmm = [0x5555_6666_7777_8888; 32];
        };
        let code = [&moves[..], &[0x0f, 0x05]].concat();
        let m = guest(&code, &data);
        assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(8), "all eight are in the block");
        let (c, m) = checked(&code, &data, &set);
        // YMM0 and YMM1 are the first 32 bytes, and so is what was stored at 32.
        for r in [0, 1] {
            assert_eq!((c.xmm[2 * r], c.xmm[2 * r + 1], c.ymm[2 * r], c.ymm[2 * r + 1]), (word(&data, 0), word(&data, 8), word(&data, 16), word(&data, 24)));
        }
        for i in 0..4 {
            assert_eq!(m.read_u64(DATA + 32 + 8 * i).unwrap(), word(&data, 8 * i as usize));
        }
        // YMM9 was loaded after that store, from one byte on: its last byte is the
        // stored copy's first. YMM2 and YMM12 are YMM9; the rest are as they were.
        assert_eq!(c.ymm[19] >> 56, data[0] as u64);
        assert_eq!((c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]), (c.xmm[18], c.xmm[19], c.ymm[18], c.ymm[19]));
        assert_eq!((c.xmm[24], c.xmm[25], c.ymm[24], c.ymm[25]), (c.xmm[18], c.xmm[19], c.ymm[18], c.ymm[19]));
        assert_eq!((m.read_u64(DATA + 97).unwrap(), m.read_u64(DATA + 121).unwrap()), (c.xmm[4], c.ymm[5]));
        assert_eq!((c.ymm[6], c.xmm[7]), (0x1111_2222_3333_4444, 0x5555_6666_7777_8888));
        // The upper halves are marked as in use, and SSE's part with them.
        assert_eq!(c.in_use, 6);

        // The same and then VZEROUPPER: every upper half nothing, the lower halves
        // kept, the mark cleared.
        let code = [&moves[..], &[0xc5, 0xf8, 0x77, 0x0f, 0x05]].concat();
        let m = guest(&code, &data);
        assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(9));
        let (c, _) = checked(&code, &data, &set);
        assert_eq!(c.ymm, [0; 32]);
        assert_eq!((c.xmm[0], c.xmm[6]), (word(&data, 0), 0x5555_6666_7777_8888));
        assert_eq!(c.in_use, 2);

        // A store across two pages (the interpreter's, from within the block):
        // vmovdqu [rsi], ymm0 with RSI 9 bytes before the page's end, of memory of
        // two pages. (The data's page and the stack's first.)
        let code = [0xc5, 0xfe, 0x7f, 0x06, 0x0f, 0x05];
        let mut m = guest(&code, &data);
        m.map(DATA + 4096, 4096, R | W).unwrap();
        let mut jit = Jit::new(false, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE, &|c| {
            c.reg[RSI] = DATA + 4096 - 9;
            c.xmm[1] = 0x0102_0304_0506_0708;
            c.ymm[1] = 0x1112_1314_1516_1718;
        });
        assert_eq!((m.read_u64(DATA + 4096 - 1).unwrap(), m.read_u64(DATA + 4096 + 15).unwrap(), c.rip), (0x0102_0304_0506_0708, 0x1112_1314_1516_1718, CODE + 6));

        // VZEROUPPER alone: no part of the state is marked by it.
        let (c, _) = checked(&[0xc5, 0xf8, 0x77, 0x0f, 0x05], &[], &|c| c.ymm = [7; 32]);
        assert_eq!((c.ymm, c.in_use), ([0; 32], 0));
    }

    #[test]
    fn a_move_of_256_bits_that_faults_has_done_nothing() {
        // vmovdqu ymm3, [rsi] and vmovdqu [rsi], ymm3 at memory the guest has not,
        // whose last 16 bytes the host has not either where its pages are of 16 KB
        // (and none of it where they are of 4): the fault is the guest's at the
        // instruction, the register and its upper half as they were.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        for (code, access) in [([0xc5, 0xfe, 0x6f, 0x1e, 0x0f, 0x05], Access::Read), ([0xc5, 0xfe, 0x7f, 0x1e, 0x0f, 0x05], Access::Write)] {
            for exact in [true, false] {
                let mut m = guest(&code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = DATA + 16384 - 16;
                c.xmm[6] = 1;
                c.xmm[7] = 2;
                c.ymm[6] = 3;
                c.ymm[7] = 4;
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(c.reg[RSI], access)));
                assert_eq!((c.rip, c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]), (CODE, 1, 2, 3, 4));
                // (The store, across two pages, was the interpreter's.)
                assert_eq!(jit.stats.faults, matches!(access, Access::Read) as u64);
            }
        }
    }

    /// An instruction behind VEX of three bytes: `map`, `pp`, whether of 256 bits,
    /// the opcode, the register written, the first source (vvvv), and the operand: a
    /// register, or memory at RSI and a byte's distance.
    fn vex3(map: u8, pp: u8, long: bool, op: u8, reg: u8, v: u8, rm: Result<u8, u8>) -> Vec<u8> {
        let (b, modrm) = match rm {
            Ok(r) => (r >> 3, 0xc0 | (reg & 7) << 3 | r & 7),
            Err(_) => (0, 0x46 | (reg & 7) << 3),
        };
        let mut code = vec![0xc4, (!reg >> 3 & 1) << 7 | 0x40 | (!b & 1) << 5 | map, (!v & 15) << 3 | (long as u8) << 2 | pp, op, modrm];
        code.extend(rm.err());
        code
    }

    /// Bytes that make comparisons, saturation and signs come out every way.
    fn telling(seed: u64) -> u64 {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..8).fold(0, |all, i| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            all | ([0x00, 0x01, 0x7f, 0x80, 0xff, 0x40, 0xc0, 0x02][(x >> 29 & 7) as usize] as u64) << (8 * i)
        })
    }

    #[test]
    fn packed_of_256_bits_as_a_haswell() {
        // R242. Every instruction that is element by element, of 256 bits: of three
        // registers, the register written its own first source, its own operand,
        // both; of the upper eight; and with its operand in memory at any address.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        use crate::jit::translate::translate;
        let mut ops: Vec<(u8, u8, u8)> = Vec::new();
        for op in [0x14, 0x15, 0x54, 0x55, 0x56, 0x57] {
            ops.extend([(1, 0, op), (1, 1, op)]);
        }
        for op in [
            0xdb, 0xdf, 0xeb, 0xef, 0x60, 0x61, 0x62, 0x64, 0x65, 0x66, 0x68, 0x69, 0x6a, 0x6c, 0x6d, 0x74, 0x75, 0x76, 0xd4, 0xda, 0xde, 0xf8, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd,
            0xfe, 0xd5, 0xd8, 0xd9, 0xdc, 0xdd, 0xe0, 0xe3, 0xe8, 0xe9, 0xea, 0xec, 0xed, 0xee,
        ] {
            ops.push((1, 1, op));
        }
        for op in [0x29, 0x37, 0x38, 0x39, 0x3a, 0x3b, 0x3c, 0x3d, 0x3e, 0x3f, 0x40] {
            ops.push((2, 1, op));
        }
        let data: Vec<u8> = (0..12u64).flat_map(|i| telling(100 + i).to_le_bytes()).collect();
        let set = |c: &mut Cpu| {
            c.reg[RSI] = DATA;
            for i in 0..32 {
                c.xmm[i] = telling(i as u64);
                c.ymm[i] = telling(40 + i as u64);
            }
            // Two registers alike in places, for the comparisons.
            c.xmm[6] = c.xmm[4] ^ 0xff00;
            c.ymm[7] = c.ymm[5];
        };
        for &(map, pp, op) in &ops {
            let forms = [
                vex3(map, pp, true, op, 1, 2, Ok(3)),
                vex3(map, pp, true, op, 1, 1, Ok(3)),
                vex3(map, pp, true, op, 3, 2, Ok(3)),
                vex3(map, pp, true, op, 2, 2, Ok(2)),
                vex3(map, pp, true, op, 9, 10, Ok(12)),
                vex3(map, pp, true, op, 1, 2, Err(0)),
                vex3(map, pp, true, op, 13, 13, Err(33)),
                // And of 128 bits, which the same table translates.
                vex3(map, pp, false, op, 1, 2, Ok(3)),
                vex3(map, pp, false, op, 5, 5, Err(7)),
            ];
            for form in forms {
                let code = [&form[..], &[0x0f, 0x05]].concat();
                let m = guest(&code, &data);
                assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(1), "{form:02x?} is in the block");
                let (c, _) = checked(&code, &data, &set);
                assert_eq!(c.in_use, if form[2] & 4 != 0 { 6 } else { 2 }, "{form:02x?}");
            }
        }

        // Said outright. vpcmpeqb ymm1, ymm2, ymm3; vpandn ymm4, ymm1, ymm2;
        // vpmovmskb eax, ymm1; vpmovmskb r9d, ymm4; vpor ymm12, ymm4, [rsi+1].
        let code = [
            &[0xc5, 0xed, 0x74, 0xcb, 0xc5, 0xf5, 0xdf, 0xe2, 0xc5, 0xfd, 0xd7, 0xc1, 0xc5, 0x7d, 0xd7, 0xcc][..],
            &[0xc5, 0x5d, 0xeb, 0x66, 0x01, 0x0f, 0x05],
        ]
        .concat();
        let m = guest(&code, &data);
        assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(5));
        let (c, _) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (0x8877_6655_4433_2211, 0x00ff_eedd_ccbb_aa99, 0x0102_0304_0506_0708, 0x8090_a0b0_c0d0_e0f0);
            (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (0x8877_0055_4433_0011, 0x00ff_eedd_0000_aa99, 0x0102_0304_0506_0708, 0x0090_a0b0_c0d0_e000);
        });
        // Where the bytes are equal, all ones: bytes 1 and 5 of the first eight
        // differ, 2 and 3 of the next; then none, and the first and last.
        assert_eq!((c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]), (0xffff_00ff_ffff_00ff, 0xffff_ffff_0000_ffff, !0, 0x00ff_ffff_ffff_ff00));
        assert_eq!(c.reg[RAX], 0x7eff_f3dd);
        // Not the equal, and YMM2: its bytes where they differ.
        assert_eq!((c.xmm[8], c.xmm[9], c.ymm[8], c.ymm[9]), (0x0000_6600_0000_2200, 0x0000_0000_ccbb_0000, 0, 0x8000_0000_0000_00f0));
        // (Of those, the top bits set: byte 5 of the first eight is 66h, which has
        // none; bytes 2 and 3 of the next; the first and last of all.)
        assert_eq!(c.reg[9], 0x8100_0c00);
        let word = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        assert_eq!((c.xmm[24], c.ymm[25]), (c.xmm[8] | word(1), c.ymm[9] | word(25)));
        assert_eq!(c.in_use, 6);
    }

    #[test]
    fn an_upper_half_is_made_nothing_once_in_a_block() {
        // R290. vpaddd xmm1, xmm2, xmm3 (A, behind VEX, of 128 bits: the upper
        // half of YMM1 is nothing after), vpaddd ymm1, ymm2, ymm3 (Y), vpaddd
        // xmm4, xmm2, xmm3 (B), vzeroupper (Z).
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        use crate::jit::translate::translate;
        let (a, y, b, z) = ([0xc5u8, 0xe9, 0xfe, 0xcb], [0xc5u8, 0xed, 0xfe, 0xcb], [0xc5u8, 0xe9, 0xfe, 0xe3], [0xc5u8, 0xf8, 0x77]);
        let program = |parts: &[&[u8]]| [&parts.concat()[..], &[0x0f, 0x05]].concat();
        let words = |parts: &[&[u8]]| translate(&guest(&program(parts), &[]), CODE, false).unwrap().words.len();
        // The second to the same register has not the two stores (each register
        // has its own); after one of 256 bits wrote the register it has them again; after
        // VZEROUPPER none has.
        assert_eq!(words(&[&a, &b, &a, &b]) - words(&[&a, &b]), 2);
        assert_eq!(words(&[&a, &b, &b]) - words(&[&a, &b]), 1);
        assert_eq!(words(&[&a, &a, &a]) - words(&[&a, &a]), 1);
        assert_eq!(words(&[&a, &y, &a]), words(&[&a, &y]) + 3);
        assert_eq!(words(&[&z, &a, &b]) + 4, words(&[&a, &b, &z]));
        // And the CPU is left as the interpreter leaves it (`checked` holds each
        // block to it): the upper half written is nothing, the others as they were.
        for parts in [&[&a[..], &a][..], &[&a, &y, &a], &[&y, &a, &a, &y], &[&y, &a, &y, &a, &b], &[&y, &z, &a, &y, &a], &[&a, &b, &y, &z, &y, &a]] {
            let (c, _) = checked(&program(parts), &[], &|c| {
                for i in 0..32 {
                    c.xmm[i] = telling(i as u64);
                    c.ymm[i] = telling(i as u64 + 100);
                }
            });
            let last = *parts.last().unwrap();
            let want = if last == &y[..] { None } else { Some([0, 0]) };
            if let Some(want) = want {
                assert_eq!([c.ymm[2], c.ymm[3]], want, "{parts:02x?}");
            } else {
                assert_ne!([c.ymm[2], c.ymm[3]], [0, 0], "{parts:02x?}");
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn the_upper_halves_are_at_a_multiple_of_sixteen() {
        // R289: one load or store at a constant from the CPU's pointer reaches
        // every one of them.
        let at = std::mem::offset_of!(Cpu, ymm);
        assert!(at % 16 == 0 && (at + 16 * 15) / 16 < 4096, "{at}");
    }

    #[test]
    fn moves_of_256_bits_without_the_checks() {
        // R289. Without `--strict-memory` a store of 256 bits is one store of a
        // pair, the upper half from the register it is kept in (the other tests
        // have the checks, and two stores).
        //   vmovdqu ymm1, [rsi]; vpaddd ymm2, ymm1, ymm1; vmovdqu [rsi+32], ymm2;
        //   vmovdqa ymm3, ymm2; vpxor ymm4, ymm3, ymm1; vmovdqu [rsi+64], ymm4;
        //   vmovdqu [rsi+96], ymm1; syscall
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let code = [
            0xc5, 0xfe, 0x6f, 0x0e, 0xc5, 0xf5, 0xfe, 0xd1, 0xc5, 0xfe, 0x7f, 0x56, 0x20, 0xc5, 0xfd, 0x6f, 0xda,
            0xc5, 0xe5, 0xef, 0xe1, 0xc5, 0xfe, 0x7f, 0x66, 0x40, 0xc5, 0xfe, 0x7f, 0x4e, 0x60, 0x0f, 0x05,
        ];
        let data: Vec<u8> = (0..128u8).map(|i| 0x5b ^ i.wrapping_mul(37)).collect();
        let (_, m) = with_loose(|| checked(&code, &data, &|c| c.reg[RSI] = DATA));
        let mut got = [0u8; 128];
        m.read_bytes(DATA, &mut got).unwrap();
        let mut want = [0u8; 128];
        want[..32].copy_from_slice(&data[..32]);
        want[96..].copy_from_slice(&data[..32]);
        for i in 0..8 {
            let x = u32::from_le_bytes(data[4 * i..4 * i + 4].try_into().unwrap());
            want[32 + 4 * i..36 + 4 * i].copy_from_slice(&x.wrapping_mul(2).to_le_bytes());
            want[64 + 4 * i..68 + 4 * i].copy_from_slice(&(x.wrapping_mul(2) ^ x).to_le_bytes());
        }
        assert_eq!(got, want);
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn upper_halves_kept_through_a_block() {
        // R264. Long runs of instructions in one block, each reading or writing
        // upper halves, drawn in turn from every kind there is (the element-wise
        // ones, the shifts and shuffles, the moves between registers and to and
        // from memory, the halves put in and taken out, the permutes, the floats,
        // a blend, an FMA, the broadcasts), over all sixteen registers, more than
        // the host keeps; with VZEROUPPER, an instruction of 128 bits behind VEX
        // (which makes an upper half nothing) and one of SSE (which leaves it)
        // among them. Each run as the interpreter has it, block by block and whole.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        use crate::jit::translate::translate;
        let data: Vec<u8> = (0..160u8).map(|i| 0x35 ^ i.wrapping_mul(29)).collect();
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut draw = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 20) % n
        };
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for program in 0..240 {
            programs.push((CODE + code.len() as u64, 0));
            // Some of few registers (every load a kept one), some of all sixteen.
            let many = if program % 2 == 0 { 16 } else { 5 };
            let length = 12 + draw(24);
            for _ in 0..length {
                let (a, b, c) = (draw(many) as u8, draw(many) as u8, draw(many) as u8);
                let at = draw(12) as u8 * 8;
                let one: Vec<u8> = match draw(40) {
                    // (R299.) The lookups, by a few registers; and the others that
                    // read upper halves where they are kept.
                    23..=27 => vex3(2, 1, true, if draw(2) == 0 { 0x36 } else { 0x16 }, a, b & 3, if draw(2) == 0 { Ok(c) } else { Err(at) }),
                    28 => [vex3(3, 1, true, 0x05, a, 0, Ok(b)), vec![draw(16) as u8]].concat(),
                    29 => [vex3(1, draw(2) as u8, true, 0xc6, a, b, Ok(c)), vec![draw(256) as u8]].concat(),
                    30 => vex3(1, 1, true, [0x63, 0x67, 0x6b][draw(3) as usize], a, b, if draw(2) == 0 { Ok(c) } else { Err(at) }),
                    31 => {
                        let (pre, op) = [(3, 0x12), (2, 0x12), (2, 0x16)][draw(3) as usize];
                        vex3(1, pre, true, op, a, 0, Ok(b))
                    }
                    32 => vex3(1, 1, true, [0xd2, 0xe2, 0xf3][draw(3) as usize], a, b, Ok(c)),
                    33 => vex3(2, 1, true, if draw(2) == 0 { 0x2c } else { 0x2d }, a, b, Err(at)),
                    34 => vex3(2, 1, true, if draw(2) == 0 { 0x2e } else { 0x2f }, a, b, Err(at)),
                    35 => [vex3(3, 1, true, 0x4c, a, b, Ok(c)), vec![draw(16) as u8 * 16]].concat(),
                    36 => vex3(1, 1, true, if draw(2) == 0 { 0x5d } else { 0x5f }, a, b, if draw(2) == 0 { Ok(c) } else { Err(at) }),
                    37 => [vex3(3, 1, true, if draw(2) == 0 { 0x0c } else { 0x0d }, a, b, Ok(c)), vec![draw(256) as u8]].concat(),
                    38 => [vex3(3, 1, true, 0x06, a, b, if draw(2) == 0 { Ok(c) } else { Err(at) }), vec![draw(256) as u8]].concat(),
                    39 => [vexg(3, 1, true, 0x00, a, 0, Ok(b))].concat().into_iter().enumerate().map(|(i, x)| if i == 2 { x | 4 } else { x }).chain([draw(256) as u8]).collect(),
                    0 => vex3(1, 1, true, 0xfe, a, b, Ok(c)),
                    1 => vex3(1, 1, true, 0xef, a, b, Ok(c)),
                    2 => vex3(1, 1, true, 0xef, a, b, Err(at)),
                    3 => [vex3(1, 1, true, 0x72, 2, a, Ok(b)), vec![7]].concat(),
                    4 => vex3(2, 1, true, 0x00, a, b, Ok(c)),
                    5 => [vex3(3, 1, true, 0x0f, a, b, Ok(c)), vec![4]].concat(),
                    6 => [vex3(1, 1, true, 0x70, a, 0, Ok(b)), vec![0x1b]].concat(),
                    7 => vex3(1, 1, true, 0x6f, a, 0, Ok(b)),
                    8 => vex3(1, 2, true, 0x6f, a, 0, Err(at)),
                    9 => vex3(1, 2, true, 0x7f, a, 0, Err(at)),
                    10 => [vex3(3, 1, true, 0x38, a, b, Ok(c)), vec![draw(2) as u8]].concat(),
                    11 => [vex3(3, 1, true, 0x39, a, 0, Ok(b)), vec![draw(2) as u8]].concat(),
                    12 => [vex3(3, 1, true, 0x46, a, b, Ok(c)), vec![[0x20, 0x31, 0x02, 0x13][draw(4) as usize]]].concat(),
                    13 => vex3(1, 1, true, 0x58, a, b, Ok(c)),
                    14 => [vex3(3, 1, true, 0x4b, a, b, Ok(c)), vec![draw(16) as u8 * 16]].concat(),
                    15 => {
                        let mut fma = vexg(2, 1, true, 0xb8, a, b, Ok(c));
                        fma[2] |= 4;
                        fma
                    }
                    16 => vex3(2, 1, true, 0x5a, a, 0, Err(at)),
                    17 => vex3(1, 1, true, 0xf4, a, b, Ok(c)),
                    18 => vex3(2, 1, true, 0x58, a, 0, Ok(b)),
                    19 => vex3(1, 1, false, 0xfe, a, b, Ok(c)),
                    20 => vec![0x66, 0x0f, 0xfe, 0xc0 | (a & 7) << 3 | b & 7],
                    21 if draw(3) == 0 => vec![0xc5, 0xf8, 0x77],
                    _ => vex3(1, 1, true, 0xd4, a, b, Ok(c)),
                };
                code.extend(one);
                programs.last_mut().unwrap().1 += 1;
            }
            code.extend([0x0f, 0x05]);
        }
        let mut longest = 0;
        for check in [true, false] {
            let mut m = guest(&code, &data);
            let mut jit = Jit::new(check, 1).unwrap();
            for seed in [1, 40] {
                for &(rip, length) in &programs {
                    // (Every one of them is translated: the block is the whole run,
                    // unless the arithmetic of floats ends it for the interpreter.)
                    assert_eq!(translate(&m, rip, false).map(|b| b.starts.len()), Some(length), "at {:#x}", rip - CODE);
                    longest = longest.max(length);
                    both(&mut jit, &mut m, rip, &|c| {
                        c.reg[RSI] = DATA;
                        for i in 0..32 {
                            c.xmm[i] = telling(i as u64 + seed);
                            c.ymm[i] = telling(i as u64 + seed + 100);
                        }
                    });
                }
            }
            assert!(jit.stats.entered as usize >= programs.len());
        }
        assert!(longest >= 30);
        // Said outright: the second of two that reads the upper halves the first
        // read loads neither (nothing, where a load is one of the host's
        // instructions: R289; before it a move each and three), and one that reads
        // what the first wrote loads none either.
        let words = |parts: &[&[u8]]| translate(&guest(&[&parts.concat()[..], &[0x0f, 0x05]].concat(), &[]), CODE, false).unwrap().words.len();
        let p = vex3(1, 1, true, 0xfe, 1, 2, Ok(3));
        let (same, wrote, other) = (vex3(1, 1, true, 0xef, 4, 2, Ok(3)), vex3(1, 1, true, 0xef, 4, 1, Ok(1)), vex3(1, 1, true, 0xef, 4, 5, Ok(6)));
        assert_eq!(words(&[&p, &same]) + 2, words(&[&p, &other]));
        assert_eq!(words(&[&p, &wrote]), words(&[&p, &same]));
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn the_mark_of_the_upper_halves_is_written_once_in_a_block() {
        // R245. vpcmpeqb ymm1, ymm2, ymm3 (X) and vzeroupper (Z).
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        use crate::jit::translate::translate;
        let (x, z) = ([0xc5u8, 0xed, 0x74, 0xcb], [0xc5u8, 0xf8, 0x77]);
        let program = |parts: &[&[u8]]| [&parts.concat()[..], &[0x0f, 0x05]].concat();
        let words = |parts: &[&[u8]]| translate(&guest(&program(parts), &[]), CODE, false).unwrap().words.len();
        // One after VZEROUPPER has the mark's four instructions again; one after
        // another has not. (And it loads its two sources' upper halves again, one
        // instruction each, where one after another reads them where they are
        // kept: R264, R289.)
        assert_eq!(words(&[&x, &z, &x]), words(&[&x, &x, &z]) + 4 + 2);
        assert_eq!(words(&[&x, &x]) - words(&[&x]), words(&[&x, &x, &x]) - words(&[&x, &x]));
        // And what the CPU is left with is the interpreter's either way.
        for (parts, in_use) in [(&[&x[..], &x][..], 6), (&[&x, &z], 2), (&[&x, &z, &x], 6), (&[&x, &x, &z, &x, &x], 6), (&[&z, &x, &z], 2)] {
            let (c, _) = checked(&program(parts), &[], &|c| c.ymm = [5; 32]);
            assert_eq!(c.in_use, in_use, "{parts:02x?}");
        }
    }

    #[test]
    fn broadcasts_as_a_haswell() {
        // R242. VPBROADCASTB, W, D and Q, of 128 bits and of 256: from another
        // register, from the register written, of the upper eight, from memory.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        use crate::jit::translate::translate;
        let data: Vec<u8> = (0..32u8).map(|i| 0xa0 + i).collect();
        for (op, bits) in [(0x78u8, 8u32), (0x79, 16), (0x58, 32), (0x59, 64)] {
            for long in [false, true] {
                for (reg, rm) in [(1u8, Ok(2u8)), (1, Ok(1)), (9, Ok(12)), (3, Err(5u8)), (14, Err(0))] {
                    let form = vex3(2, 1, long, op, reg, 0, rm);
                    let code = [&form[..], &[0x0f, 0x05]].concat();
                    let m = guest(&code, &data);
                    assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(1), "{form:02x?} is in the block");
                    let (c, _) = checked(&code, &data, &|c| {
                        c.reg[RSI] = DATA;
                        for i in 0..32 {
                            c.xmm[i] = 0x0807_0605_0403_0201 + i as u64;
                            c.ymm[i] = 0x1111_2222_3333_4444;
                        }
                    });
                    // The element, and every 64 bits of the register that many times.
                    let one = match rm {
                        Ok(r) => 0x0807_0605_0403_0201 + 2 * r as u64,
                        Err(at) => u64::from_le_bytes(data[at as usize..at as usize + 8].try_into().unwrap()),
                    } & (!0 >> (64 - bits));
                    let all = (0..64 / bits).fold(0, |all, i| all | one << (i * bits));
                    let upper = if long { all } else { 0 };
                    let r = 2 * reg as usize;
                    assert_eq!((c.xmm[r], c.xmm[r + 1], c.ymm[r], c.ymm[r + 1]), (all, all, upper, upper), "{form:02x?}");
                    assert_eq!(c.in_use, if long { 6 } else { 2 });
                }
            }
        }
        // As an Ivy Bridge none of them is the translator's (nor the machine's).
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
        let m = guest(&[0xc4, 0xe2, 0x79, 0x78, 0xca, 0x0f, 0x05], &[]);
        assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), None);
        let m = guest(&[0xc5, 0xed, 0x74, 0xcb, 0x0f, 0x05], &[]);
        assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), None);
    }

    #[test]
    fn an_operand_of_256_bits_that_faults_has_done_nothing() {
        // R242. Each kind that reads memory, at memory the guest has not (whose
        // last 16 bytes the host has not either where its pages are of 16 KB; the
        // broadcasts' at memory neither has): vpcmpeqb ymm3, ymm3, [rsi]; vpandn
        // ymm3, ymm5, [rsi]; vpbroadcastb ymm3, [rsi]; vpbroadcastq xmm3, [rsi].
        // The fault is the guest's at the instruction, the register and its upper
        // half as they were.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let cases: [(&[u8], u64); 4] = [
            (&[0xc5, 0xe5, 0x74, 0x1e, 0x0f, 0x05], DATA + 16384 - 16),
            (&[0xc5, 0xd5, 0xdf, 0x1e, 0x0f, 0x05], DATA + 16384 - 16),
            (&[0xc4, 0xe2, 0x7d, 0x78, 0x1e, 0x0f, 0x05], DATA + 16384),
            (&[0xc4, 0xe2, 0x79, 0x59, 0x1e, 0x0f, 0x05], DATA + 16384),
        ];
        for (code, at) in cases {
            for exact in [true, false] {
                let mut m = guest(code, &[0xaa; 4096]);
                let mut jit = Jit::new(exact, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[RSI] = at;
                (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (1, 2, 3, 4);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(at, Access::Read)), "{code:02x?}");
                assert_eq!((c.rip, c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]), (CODE, 1, 2, 3, 4), "{code:02x?}");
                assert_eq!(jit.stats.faults, 1, "{code:02x?}: the block ran into it");
            }
        }
    }

    #[test]
    fn flags_that_are_dead_are_not_recorded_and_live_ones_are() {
        use crate::jit::translate::translate;
        let words = |code: &[u8], exact: bool| {
            let m = guest(code, &[]);
            translate(&m, CODE, exact).unwrap().words.len()
        };
        // add eax, ebx; add ecx, edx; syscall: the first add's flags die at the second,
        // whose own are read by whatever comes after. One record fewer than exact.
        let two = [0x01, 0xd8, 0x01, 0xd1, 0x0f, 0x05];
        assert_eq!(words(&two, true) - words(&two, false), 3);
        // add eax, ebx; mov ecx, eax; syscall: nothing writes them again. All kept.
        let live = [0x01, 0xd8, 0x89, 0xc1, 0x0f, 0x05];
        assert_eq!(words(&live, true), words(&live, false));
        // Shifts in a row: each of three but the last without its record (a constant
        // and three moves each).
        let shifts = [0xc1, 0xe0, 0x03, 0xc1, 0xe8, 0x05, 0xc1, 0xe0, 0x07, 0xc1, 0xf8, 0x02, 0x0f, 0x05];
        assert_eq!(words(&shifts, true) - words(&shifts, false), 3 * 4);
        // A compare read by its own jump, both ways then writing the flags: no record
        // of it. The block goes on past the jump (R018): four instructions, and one
        // record, the last addition's, which the SYSCALL may read.
        //  0 cmp eax, ebx; 2 jne +2; 4 add ecx, edx (falls to 6); 6 add esi, edi; syscall
        let both_die = [0x39, 0xd8, 0x75, 0x02, 0x01, 0xd1, 0x01, 0xfe, 0x0f, 0x05];
        assert_eq!(shape(&both_die, false), (4, 1));
        // With every record written a block ends at its jump: the compare's.
        assert_eq!(shape(&both_die, true), (2, 1));
        // The same with a way that reads them (jb at the first jump's target, which
        // is another block there and has no flags of the host's): the compare's
        // record on that way; and the addition's, read by the jb when it is come to
        // in the block, on both of the jb's ways (the SYSCALL after may read them).
        //  0 cmp; 2 jne +2; 4 add ecx, edx; 6 jb +0; 8 syscall
        let one_reads = [0x39, 0xd8, 0x75, 0x02, 0x01, 0xd1, 0x72, 0x00, 0x0f, 0x05];
        assert_eq!(shape(&one_reads, false), (4, 3));
        // A jump that the host's flags cannot answer (parity) reads the record, and
        // is the interpreter's: the block is the compare alone, with its record.
        let parity = [0x39, 0xd8, 0x7a, 0x02, 0x01, 0xd1, 0x01, 0xfe, 0x0f, 0x05];
        assert_eq!(shape(&parity, false), (1, 1));
        // Across a jump and a call to constants: add; jmp +0; add: dead.
        let across = [0x01, 0xd8, 0xeb, 0x00, 0x01, 0xd1, 0x0f, 0x05];
        assert_eq!(words(&across, true) - words(&across, false), 3);
        // Before a return: live.
        let ret = [0x01, 0xd8, 0xc3];
        assert_eq!(words(&ret, true), words(&ret, false));
        // What was read to decide is said, so that a store there is known of.
        let m = guest(&across, &[]);
        let built = translate(&m, CODE, false).unwrap();
        assert_eq!((built.end, built.seen), (CODE + 4, Some((CODE + 2, CODE + 6))));
    }

    #[test]
    fn a_kept_block_is_taken_only_where_every_byte_it_rests_on_is_the_same() {
        use crate::jit::cache;
        // add eax, ebx; jmp +0 | add ecx, edx; syscall: the block is the first two,
        // and it read the third to find the add's flags dead (R084, ADR 0021).
        let across = [0x01, 0xd8, 0xeb, 0x00, 0x01, 0xd1, 0x0f, 0x05];
        let m = guest(&across, &[]);
        let built = translate(&m, CODE, false).unwrap();
        assert!(built.read.contains(&(CODE + 4, CODE + 6)), "{:x?}", built.read);
        let e = cache::entry(CODE, &built, &m).unwrap();
        let back = cache::read(&e, &m).expect("the same bytes: taken");
        assert_eq!((&back.words, &back.starts, back.end, back.seen, &back.pads, &back.lookups, back.body), (&built.words, &built.starts, built.end, built.seen, &built.pads, &built.lookups, built.body));
        // A byte of the block's own changed (add eax, ebx to add eax, edx), and one of
        // what it read past its end (add ecx, edx to add ebx, edx): not taken.
        for (at, byte) in [(1, 0xd0), (5, 0xd3)] {
            let mut other = across;
            other[at] = byte;
            assert!(cache::read(&e, &guest(&other, &[])).is_none(), "byte {at} changed");
        }
        // In a file, by key; a second block added keeps the first.
        let file = cache::merged(&[], 0, &[(cache::key(CODE, false), e.clone())]).unwrap();
        assert!(cache::find_in(&file, 1, cache::key(CODE, false), &m).is_some());
        assert!(cache::find_in(&file, 1, cache::key(CODE, true), &m).is_none(), "made ordered is another key");
        let second = translate(&m, CODE + 4, false).unwrap();
        let file = cache::merged(&file, 1, &[(cache::key(CODE + 4, false), cache::entry(CODE + 4, &second, &m).unwrap())]).unwrap();
        assert_eq!(cache::find_in(&file, 2, cache::key(CODE, false), &m).map(|b| b.words), Some(built.words));
        assert_eq!(cache::find_in(&file, 2, cache::key(CODE + 4, false), &m).map(|b| b.end), Some(second.end));
        // Other code at the same address, made again and added: the new entry is
        // taken, and the file keeps no bytes of the one it replaced (R087: such
        // orphans grew one file to 1.1 GB).
        let mut other = across;
        other[1] = 0xd0;
        let o = guest(&other, &[]);
        let again = cache::entry(CODE, &translate(&o, CODE, false).unwrap(), &o).unwrap();
        let before = file.len();
        let file = cache::merged(&file, 2, &[(cache::key(CODE, false), again.clone())]).unwrap();
        assert!(cache::find_in(&file, 2, cache::key(CODE, false), &o).is_some(), "the new entry");
        assert!(cache::find_in(&file, 2, cache::key(CODE, false), &m).is_none(), "not the old");
        assert!(cache::find_in(&file, 2, cache::key(CODE + 4, false), &m).is_some(), "the other block kept");
        assert_eq!(file.len(), before - e.len() + again.len());
    }

    #[test]
    fn a_store_into_code_between_a_comparison_and_its_jump_keeps_the_comparison() {
        // cmp eax, ebx; mov [rdi], ecx; jne done; mov edx, 1; done: syscall. The jump
        // is answered by the host's flags, so the comparison writes no record; the
        // store is into the page that holds the block, which the host then refuses,
        // and the interpreter goes on from the store (R085: the JVM writing its own
        // code from `libjvm`, whose jump then went the wrong way).
        let code = [0x39, 0xd8, 0x89, 0x0f, 0x75, 0x05, 0xba, 0x01, 0x00, 0x00, 0x00, 0x0f, 0x05];
        let mut m = Mem::reserve().unwrap();
        m.map(CODE, 4096, R | W | X).unwrap();
        m.write_bytes(CODE, &code).unwrap();
        m.map(DATA, 4096, R | W).unwrap();
        let mut jit = Jit::new(false, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE, &|c| {
            c.reg[RAX] = 1;
            c.reg[RBX] = 2;
            c.reg[crate::cpu::RDI] = CODE + 0x800;
            // The flags before: equal, which the jump would take for the comparison's.
            c.rflags |= 0x40;
        });
        assert_eq!(c.reg[RDX], 0, "the jump taken: not equal");
        assert!(jit.stats.faults >= 1, "the store was refused");
    }

    #[test]
    fn the_entry_of_a_method_compiled_for_a_running_loop() {
        // What HotSpot's C2 wrote as the entry of `BigInteger::implMultiplyToLen`
        // compiled for a loop that was running (on-stack replacement; R098), less
        // its first store far below the stack: the frame made, the entry's guard
        // (a comparison and a jump the block goes on past), the loop's variables
        // taken from the buffer RSI points at, RDI given the buffer, and the address
        // to call in R10. Run once for each replacement: a block only where blocks
        // are made at the first arrival.
        let mut code = vec![
            0x55, 0x48, 0x83, 0xec, 0x50, // push rbp; sub rsp, 0x50
            0x41, 0x81, 0x7f, 0x20, 0, 0, 0, 0, // cmp dword [r15 + 0x20], 0
            0x0f, 0x85, 0x41, 0, 0, 0, // jne away
            0x4c, 0x8b, 0x56, 0x68, 0x4c, 0x89, 0x14, 0x24, // mov r10, [rsi + 0x68]; mov [rsp], r10
            0x4c, 0x8b, 0x56, 0x58, 0x4c, 0x89, 0x54, 0x24, 0x08, // mov r10, [rsi + 0x58]; mov [rsp + 8], r10
            0x44, 0x8b, 0x6e, 0x10, 0x48, 0x8b, 0x6e, 0x48, // mov r13d, [rsi + 0x10]; mov rbp, [rsi + 0x48]
            0x44, 0x8b, 0x56, 0x38, 0x44, 0x89, 0x54, 0x24, 0x10, // mov r10d, [rsi + 0x38]; mov [rsp + 0x10], r10d
            0x4c, 0x8b, 0x76, 0x28, 0x44, 0x8b, 0x5e, 0x20, // mov r14, [rsi + 0x28]; mov r11d, [rsi + 0x20]
            0x44, 0x89, 0x5c, 0x24, 0x14, 0x8b, 0x5e, 0x18, // mov [rsp + 0x14], r11d; mov ebx, [rsi + 0x18]
            0x48, 0x8b, 0xfe, // mov rdi, rsi
            0x49, 0xba, 0x90, 0xdc, 0x7e, 0xe7, 0x7f, 0, 0, 0, // mov r10, 0x7fe77edc90
            0x0f, 0x05, // syscall (for the call through R10)
        ];
        let away = code.len();
        code.extend([0xba, 2, 0, 0, 0, 0x0f, 0x05]); // away: mov edx, 2; syscall
        assert_eq!(away, 19 + 0x41, "the jump's distance");
        // The buffer: a word at each place, all different, the high halves set.
        let mut data = vec![0u8; 0x100];
        for i in 0..0x20 {
            data[8 * i..8 * i + 8].copy_from_slice(&(0x1111_0000_c4dd_0000u64 + 0x101 * i as u64).to_le_bytes());
        }
        for guard in [0u32, 1] {
            let mut data = data.clone();
            data[0xc0..0xc4].copy_from_slice(&guard.to_le_bytes());
            let (c, m) = checked(&code, &data, &|c| {
                c.reg[RSI] = DATA;
                c.reg[crate::cpu::RDI] = 0xdead;
                c.reg[15] = DATA + 0xa0;
                c.reg[crate::cpu::RBP] = 0x7777;
            });
            if guard == 0 {
                assert_eq!((c.reg[crate::cpu::RDI], c.reg[10]), (DATA, 0x7f_e77e_dc90), "the buffer, and where to call");
                assert_eq!(m.read_u64(c.reg[crate::cpu::RSP]), m.read_u64(DATA + 0x68));
            } else {
                assert_eq!(c.reg[RDX], 2);
            }
        }
    }

    #[test]
    fn a_store_into_code_after_a_jump_the_block_goes_on_past() {
        // cmp eax, ebx; jb away; mov [rdi], ecx; jne done; mov edx, 1; done: syscall;
        // away: mov edx, 2; syscall. The block goes on past JB (R018) with the
        // comparison's flags in the host's; the store into the block's own page is
        // refused and the interpreter goes on from it to JNE (R085).
        let code = [0x39, 0xd8, 0x72, 0x0d, 0x89, 0x0f, 0x75, 0x05, 0xba, 0x01, 0x00, 0x00, 0x00, 0x0f, 0x05, 0x90, 0x90, 0xba, 0x02, 0x00, 0x00, 0x00, 0x0f, 0x05];
        for (rax, rbx) in [(2, 1), (1, 1), (1, 2)] {
            let mut m = Mem::reserve().unwrap();
            m.map(CODE, 4096, R | W | X).unwrap();
            m.write_bytes(CODE, &code).unwrap();
            m.map(DATA, 4096, R | W).unwrap();
            let mut jit = Jit::new(false, 1).unwrap();
            both(&mut jit, &mut m, CODE, &|c| {
                c.reg[RAX] = rax;
                c.reg[RBX] = rbx;
                c.reg[crate::cpu::RDI] = CODE + 0x800;
                c.rflags |= 0x41;
            });
        }
    }

    #[test]
    fn a_store_into_code_between_flags_and_what_reads_them() {
        // cmp eax, ebx; mov [rdi], ecx; then one that reads the flags; syscall.
        let readers: &[&[u8]] = &[
            &[0x0f, 0x94, 0xc2],       // sete dl
            &[0x0f, 0x44, 0xd6],       // cmove edx, esi
            &[0x83, 0xd2, 0x00],       // adc edx, 0
            &[0x0f, 0x92, 0xc2],       // setb dl
        ];
        for reader in readers {
            let code = [&[0x39, 0xd8, 0x89, 0x0f][..], reader, &[0x0f, 0x05]].concat();
            let mut m = Mem::reserve().unwrap();
            m.map(CODE, 4096, R | W | X).unwrap();
            m.write_bytes(CODE, &code).unwrap();
            m.map(DATA, 4096, R | W).unwrap();
            let mut jit = Jit::new(false, 1).unwrap();
            both(&mut jit, &mut m, CODE, &|c| {
                c.reg[RAX] = 1;
                c.reg[RBX] = 2;
                c.reg[crate::cpu::RSI] = 7;
                c.reg[crate::cpu::RDI] = CODE + 0x800;
                c.rflags |= 0x41;
            });
            assert!(jit.stats.faults >= 1, "{reader:02x?}: the store was refused");
        }
    }

    #[test]
    fn the_jvms_decision_where_a_compiled_method_is_put() {
        // `ciEnv::register_method` of HotSpot (Temurin 21), from `libjvm` + 0x5d81d4
        // (R100): flags gathered into a byte, then
        //   cmp dword [rbp - 0x50], -1; mov [r14 + 0x68], al; mov [r14 + 0x13c], ecx;
        //   je taken
        // The two stores are into the new method, which lies in the code cache.
        // Here: taken: mov edx, 2; syscall. Not taken: mov edx, 1; syscall.
        let body = [
            0x0f, 0xb6, 0x4d, 0x8c, 0x0f, 0xb6, 0x45, 0x90, 0xc1, 0xe1, 0x03, 0xc1, 0xe0, 0x02, 0x0a, 0x45, 0x98, 0x89, 0xca,
            0x41, 0x0f, 0xb6, 0x4e, 0x68, 0x09, 0xd0, 0x83, 0xe1, 0xf2, 0x83, 0xe0, 0x0d, 0x89, 0xca, 0x8b, 0x4d, 0x58, 0x09, 0xd0,
            0x83, 0x7d, 0xb0, 0xff, // cmp dword [rbp - 0x50], -1
            0x41, 0x88, 0x46, 0x68, // mov [r14 + 0x68], al
            0x41, 0x89, 0x8e, 0x3c, 0x01, 0x00, 0x00, // mov [r14 + 0x13c], ecx
            0x0f, 0x84, 0x09, 0x00, 0x00, 0x00, // je taken
            // Both ways the flags are written before they are read, as in the JVM:
            // the comparison's are the jump's alone.
            0xba, 0x01, 0x00, 0x00, 0x00, 0x39, 0xc0, 0x0f, 0x05, // mov edx, 1; cmp eax, eax; syscall
            0xba, 0x02, 0x00, 0x00, 0x00, 0x39, 0xc0, 0x0f, 0x05, // taken: mov edx, 2; cmp eax, eax; syscall
        ];
        // Where the new method lies: in the page of the code itself (the store is
        // into the thread's own blocks' page), and two of the guest's pages on (data
        // beside code where the host's pages are 16 KB).
        // And the same from nine bytes before, as the JVM's block begins: test r14, r14;
        // je (to the last two instructions; not taken: the block goes on past it).
        let mut whole = vec![0x4d, 0x85, 0xf6, 0x0f, 0x84];
        whole.extend((body.len() as u32 - 9).to_le_bytes());
        whole.extend(body);
        for (code, method, low) in [(&body[..], CODE + 0x800, 0u8), (&body[..], CODE + 0x2800, 0), (&whole[..], CODE + 0x800, 0), (&whole[..], CODE + 0x2800, 0), (&whole[..], CODE + 0x2800, 1)] {
            let mut m = Mem::reserve().unwrap();
            m.map(CODE, 4096, R | W | X).unwrap();
            m.write_bytes(CODE, code).unwrap();
            m.map(CODE + 0x2000, 4096, R | W).unwrap();
            m.map(DATA, 4096, R | W).unwrap();
            // The byte the flags are gathered from: nothing, or one of them.
            m.write_bytes(DATA + 0x800 - 0x68, &[low]).unwrap();
            let mut jit = Jit::new(false, 1).unwrap();
            // Twice each: the second time the blocks the first left are there.
            for (round, bci) in [(0, -1i32), (1, 7), (2, 7), (3, -1), (4, -1), (5, 7)] {
                m.write_bytes(DATA + 0x800 - 0x50, &bci.to_le_bytes()).unwrap();
                // Another thread's block lies in the method's page: closed, and no
                // block of this thread's in it.
                if method >= CODE + 0x2000 {
                    m.mark_code(method & !(PAGE - 1), (method & !(PAGE - 1)) + 1, true).unwrap();
                }
                let mut c = Cpu::new(CODE, DATA + 4096);
                c.reg[crate::cpu::RBP] = DATA + 0x800;
                c.reg[14] = method;
                // The flags before say the opposite of what the comparison will.
                c.rflags = c.rflags & !0x40 | if bci == -1 { 0 } else { 0x40 };
                assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall), "{} bytes, the method at {method:#x}, {low}, round {round}: not run to its end", code.len());
                assert_eq!(c.reg[RDX], if bci == -1 { 2 } else { 1 }, "{} bytes, the method at {method:#x}, {low}, round {round}, entry_bci {bci}", code.len());
            }
            assert!(jit.stats.forgotten + jit.stats.beside >= 1, "the method at {method:#x}: no store was refused");
        }
    }

    #[test]
    fn instructions_behind_vex_in_a_block() {
        // As OpenSSL's AVX rounds have them (R123): vmovdqu xmm0, [rsi]; vpshufb
        // xmm0, xmm0, xmm1; vpaddd xmm2, xmm0, [rsi+1] (memory at no multiple of
        // 16); vmovdqa [rsi+16], xmm2; vpalignr xmm3, xmm2, xmm0, 4; vpsrld xmm4,
        // xmm3, 7; vpxor xmm5, xmm4, xmm3; syscall.
        let code = [
            0xc5, 0xfa, 0x6f, 0x06, 0xc4, 0xe2, 0x79, 0x00, 0xc1, 0xc5, 0xf9, 0xfe, 0x56, 0x01, 0xc5, 0xf9, 0x7f, 0x56, 0x10,
            0xc4, 0xe3, 0x69, 0x0f, 0xd8, 0x04, 0xc5, 0xd9, 0x72, 0xd3, 0x07, 0xc5, 0xd9, 0xef, 0xeb, 0x0f, 0x05,
        ];
        let data: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37) ^ 0x5a).collect();
        let m = guest(&code, &data);
        assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(7), "all seven are in the block");
        let (c, m) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            c.xmm[2] = 0x8003_0201_0f0e_0d0c;
            c.xmm[3] = 0x0706_0504_ff00_0908;
            // Every upper half holds something: those written are zero after.
            c.ymm = [0x1111_2222_3333_4444; 32];
        });
        for (i, upper) in c.ymm.chunks(2).enumerate().take(8) {
            let written = matches!(i, 0 | 2 | 3 | 4 | 5);
            assert_eq!(upper, if written { [0, 0] } else { [0x1111_2222_3333_4444; 2] }, "the upper half of YMM{i}");
        }
        // What was stored is XMM2, and is not nothing.
        let stored = (m.read_u64(DATA + 16).unwrap(), m.read_u64(DATA + 24).unwrap());
        assert_eq!(stored, (c.xmm[4], c.xmm[5]));
        assert_ne!(stored, (0, 0));
        // Of 256 bits, with W, and with a prefix before it: not read.
        for code in [&[0xc5, 0xdd, 0xef, 0xeb, 0x0f, 0x05][..], &[0xc4, 0xe1, 0xd9, 0xef, 0xeb, 0x0f, 0x05], &[0x66, 0xc5, 0xd9, 0xef, 0xeb, 0x0f, 0x05]] {
            assert!(translate(&guest(code, &[]), CODE, false).is_none(), "{code:02x?}");
        }
    }

    #[test]
    fn aes_and_the_carry_less_multiplication_in_a_block() {
        // As OpenSSL has them (R125), in their legacy forms and behind VEX, the
        // operand a register and memory:
        //   aesenc xmm0, xmm1; aesenclast xmm0, [rsi]; aesdec xmm2, xmm1;
        //   aesdeclast xmm2, xmm2; pshufb xmm3, xmm1;
        //   pclmulqdq xmm3, xmm1, 00h / 01h / 10h / 11h, each into the next;
        //   vaesenc xmm4, xmm0, xmm3; vpclmulqdq xmm5, xmm4, [rsi+1], 10h; syscall
        if !std::arch::is_aarch64_feature_detected!("aes") {
            return;
        }
        let code = [
            0x66, 0x0f, 0x38, 0xdc, 0xc1, 0x66, 0x0f, 0x38, 0xdd, 0x06, 0x66, 0x0f, 0x38, 0xde, 0xd1, 0x66, 0x0f, 0x38, 0xdf, 0xd2,
            0x66, 0x0f, 0x38, 0x00, 0xd9, 0x66, 0x0f, 0x3a, 0x44, 0xd9, 0x00, 0x66, 0x0f, 0x3a, 0x44, 0xd9, 0x01, 0x66, 0x0f, 0x3a,
            0x44, 0xd9, 0x10, 0x66, 0x0f, 0x3a, 0x44, 0xd9, 0x11, 0xc4, 0xe2, 0x79, 0xdc, 0xe3, 0xc4, 0xe3, 0x59, 0x44, 0x6e, 0x01,
            0x10, 0x0f, 0x05,
        ];
        let data: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(91) ^ 0xa7).collect();
        let m = guest(&code, &data);
        assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(11), "all eleven are in the block");
        let (c, _) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            c.xmm[..8].copy_from_slice(&[0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210, 0x0f1e_2d3c_4b5a_6978, 0x8796_a5b4_c3d2_e1f0, 0xdead_beef_0bad_f00d, 0x1357_9bdf_0246_8ace, 0x8003_0201_0f0e_0d0c, 0x0706_0504_ff00_0908]);
            c.ymm = [0x1111_2222_3333_4444; 32];
        });
        // The legacy forms leave the upper halves; those behind VEX make them zero.
        for (i, upper) in c.ymm.chunks(2).enumerate().take(6) {
            assert_eq!(upper, if i >= 4 { [0, 0] } else { [0x1111_2222_3333_4444; 2] }, "the upper half of YMM{i}");
        }
        assert!(c.xmm[..12].chunks(2).all(|x| x != [0, 0]));
    }

    #[test]
    fn scalar_floats_behind_vex_in_a_block() {
        // As glibc's functions for AVX have them (R126):
        //   vmovsd xmm0, [rsi]; vmulsd xmm1, xmm0, [rsi+8]; vaddsd xmm2, xmm1, xmm0;
        //   vsubsd xmm2, xmm2, xmm1; vmovapd xmm3, xmm2; vmovsd xmm4, xmm3, xmm0;
        //   vmovsd xmm0, xmm1, xmm0 (the operand is the register written);
        //   vcvtsi2sd xmm5, xmm4, rax; vandpd xmm6, xmm5, xmm4; vcomisd xmm6, xmm5;
        //   vmovq rbx, xmm6; vcvttsd2si rdx, xmm5; vmovsd [rsi+16], xmm2;
        //   vsqrtsd xmm7, xmm3, xmm5; vdivsd xmm7, xmm7, [rsi];
        //   vmovq xmm9, xmm10 (by D6h: the register written is the operand); syscall
        let code = [
            0xc5, 0xfb, 0x10, 0x06, 0xc5, 0xfb, 0x59, 0x4e, 0x08, 0xc5, 0xf3, 0x58, 0xd0, 0xc5, 0xeb, 0x5c, 0xd1, 0xc5, 0xf9, 0x28, 0xda,
            0xc5, 0xe3, 0x10, 0xe0, 0xc5, 0xf3, 0x10, 0xc0, 0xc4, 0xe1, 0xdb, 0x2a, 0xe8, 0xc5, 0xd1, 0x54, 0xf4, 0xc5, 0xf9, 0x2f, 0xf5,
            0xc4, 0xe1, 0xf9, 0x7e, 0xf3, 0xc4, 0xe1, 0xfb, 0x2c, 0xd5, 0xc5, 0xfb, 0x11, 0x56, 0x10, 0xc5, 0xe3, 0x51, 0xfd,
            0xc5, 0xc3, 0x5e, 0x3e, 0xc4, 0x41, 0x79, 0xd6, 0xd1, 0x0f, 0x05,
        ];
        let mut data = Vec::new();
        data.extend(1.5f64.to_le_bytes());
        data.extend(2.25f64.to_le_bytes());
        data.extend([0u8; 16]);
        let m = guest(&code, &data);
        assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(16), "all sixteen are in the block");
        let (c, m) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            c.reg[RAX] = 7 << 40 | 3;
            // The upper element of every register and every upper half holds
            // something: what a scalar instruction takes from its first source.
            for i in 0..16 {
                c.xmm[2 * i] = (i as f64 + 0.5).to_bits();
                c.xmm[2 * i + 1] = 0xaaaa_0000_0000_0000 | i as u64;
            }
            c.ymm = [0x1111_2222_3333_4444; 32];
        });
        let low = |i: usize| f64::from_bits(c.xmm[2 * i]);
        // 1.5 * 2.25 = 3.375; + 1.5 = 4.875; - 3.375 = 1.5.
        assert_eq!((low(1), low(2), low(3)), (3.375, 1.5, 1.5));
        // vmovsd xmm4, xmm3, xmm0: the low of xmm0 (1.5), the rest of xmm3 (which
        // vmovapd took whole from xmm2, whose rest vaddsd took from xmm1, whose
        // rest vmulsd took from xmm0, which the load made zero).
        assert_eq!((low(4), c.xmm[9]), (1.5, 0));
        // vmovsd xmm0, xmm1, xmm0: its own low kept, not xmm1's (3.375).
        assert_eq!((low(0), c.xmm[1]), (1.5, c.xmm[3]));
        // vmovq xmm9, xmm10: the low of xmm10, the rest zero, and the upper half of
        // xmm9 made zero, not xmm10's.
        assert_eq!((c.xmm[18], c.xmm[19]), (c.xmm[20], 0));
        assert_eq!(low(5), (7u64 << 40 | 3) as f64);
        assert_eq!(c.reg[RDX], 7 << 40 | 3);
        assert_eq!(c.reg[RBX], c.xmm[12]);
        assert_eq!(f64::from_bits(m.read_u64(DATA + 16).unwrap()), 1.5);
        assert_eq!(low(7), ((7u64 << 40 | 3) as f64).sqrt() / 1.5);
        for (i, upper) in c.ymm.chunks(2).enumerate().take(11) {
            assert_eq!(upper, if i < 8 || i == 9 { [0, 0] } else { [0x1111_2222_3333_4444; 2] }, "the upper half of YMM{i}");
        }
        // W before an instruction that has no use for it: not read.
        assert!(translate(&guest(&[0xc4, 0xe1, 0xf3, 0x58, 0xd0, 0x0f, 0x05], &[]), CODE, false).is_none());
    }

    #[test]
    fn stores_behind_vex_in_a_block() {
        // The forms that write their operand (R126). The vectors' programs for them
        // store beside their own code and are the interpreter's from there, so the
        // check on those holds nothing of these in blocks: this does.
        //   vmovups [rsi], xmm1; vmovupd xmm2, xmm1 (by 11h); vmovss xmm3, xmm4, xmm5
        //   (by 11h: the low of xmm5, the rest of xmm4); vmovsd xmm5, xmm4, xmm5 (the
        //   source is the register written); vmovss [rsi+16], xmm3; vmovaps
        //   [rsi+32], xmm2; vmovapd xmm7, xmm2 (by 29h); vmovdqa xmm0, xmm7 (by
        //   7Fh); vmovd [rsi+48], xmm0; vmovq [rsi+56], xmm0 (by D6h); syscall
        let code = [
            0xc5, 0xf8, 0x11, 0x0e, 0xc5, 0xf9, 0x11, 0xca, 0xc5, 0xda, 0x11, 0xeb, 0xc5, 0xdb, 0x11, 0xed, 0xc5, 0xfa, 0x11, 0x5e, 0x10,
            0xc5, 0xf8, 0x29, 0x56, 0x20, 0xc5, 0xf9, 0x29, 0xd7, 0xc5, 0xf9, 0x7f, 0xf8, 0xc5, 0xf9, 0x7e, 0x46, 0x30,
            0xc5, 0xf9, 0xd6, 0x46, 0x38, 0x0f, 0x05,
        ];
        let data = [0u8; 64];
        let m = guest(&code, &data);
        assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(10), "all ten are in the block");
        let (c, m) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            for i in 0..16 {
                c.xmm[2 * i] = 0x1000_0000_0000_0000 * i as u64 | 0x0102_0304_0506_0708;
                c.xmm[2 * i + 1] = 0xaaaa_0000_0000_0000 | i as u64;
            }
            c.ymm = [0x1111_2222_3333_4444; 32];
        });
        let was = |i: u64| (0x1000_0000_0000_0000 * i | 0x0102_0304_0506_0708, 0xaaaa_0000_0000_0000 | i);
        let now = |i: usize| (c.xmm[2 * i], c.xmm[2 * i + 1]);
        assert_eq!(now(2), was(1));
        // The low 32 bits of xmm5 as it was, the rest of xmm4.
        assert_eq!(now(3), (was(4).0 & !0xffff_ffff | was(5).0 & 0xffff_ffff, was(4).1));
        // Its own low 64 bits kept, the rest of xmm4.
        assert_eq!(now(5), (was(5).0, was(4).1));
        assert_eq!((now(7), now(0)), (was(1), was(1)));
        assert_eq!((m.read_u64(DATA).unwrap(), m.read_u64(DATA + 8).unwrap()), was(1));
        assert_eq!(m.read_u64(DATA + 16).unwrap(), now(3).0 & 0xffff_ffff);
        assert_eq!((m.read_u64(DATA + 32).unwrap(), m.read_u64(DATA + 40).unwrap()), was(1));
        assert_eq!((m.read_u64(DATA + 48).unwrap(), m.read_u64(DATA + 56).unwrap()), (was(1).0 & 0xffff_ffff, was(1).0));
        for (i, upper) in c.ymm.chunks(2).enumerate().take(8) {
            assert_eq!(upper, if matches!(i, 0 | 2 | 3 | 5 | 7) { [0, 0] } else { [0x1111_2222_3333_4444; 2] }, "the upper half of YMM{i}");
        }
    }

    #[test]
    fn stores_that_go_round_the_cache_in_a_block() {
        // movntdq [rsi], xmm1; vmovntdq [rsi+16], xmm2; movntps [rsi+32], xmm3;
        // vmovntpd [rsi+48], xmm4; syscall (R127). And to a register: not read.
        let code = [0x66, 0x0f, 0xe7, 0x0e, 0xc5, 0xf9, 0xe7, 0x56, 0x10, 0x0f, 0x2b, 0x5e, 0x20, 0xc5, 0xf9, 0x2b, 0x66, 0x30, 0x0f, 0x05];
        let data = [0u8; 64];
        let m = guest(&code, &data);
        assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(4));
        let (c, m) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            for i in 0..16 {
                c.xmm[2 * i] = 0x0101_0101_0101_0101 * i as u64;
                c.xmm[2 * i + 1] = 0xa0a0_0000_0000_0000 | i as u64;
            }
            c.ymm = [0x1111_2222_3333_4444; 32];
        });
        for i in 1..=4u64 {
            let at = DATA + 16 * (i - 1);
            assert_eq!((m.read_u64(at).unwrap(), m.read_u64(at + 8).unwrap()), (0x0101_0101_0101_0101 * i, 0xa0a0_0000_0000_0000 | i));
        }
        // No register is written: no upper half is made zero.
        assert_eq!(c.ymm, [0x1111_2222_3333_4444; 32]);
        assert!(translate(&guest(&[0x66, 0x0f, 0xe7, 0xc1, 0x0f, 0x05], &[]), CODE, false).is_none());
    }

    #[test]
    fn the_mechanical_rows_behind_vex_and_the_upper_halves() {
        // R129. vpmovmskb eax, xmm1 writes no XMM register: no upper half is made
        // zero (the vectors' case cannot say so: the half it would spoil is zero
        // there already). Then vpabsd xmm2, xmm3; vpminsd xmm4, xmm5, xmm6;
        // vunpcklpd xmm7, xmm5, [rsi+1]; syscall: each makes its own zero.
        let code = [
            0xc5, 0xf9, 0xd7, 0xc1, 0xc4, 0xe2, 0x79, 0x1e, 0xd3, 0xc4, 0xe2, 0x51, 0x39, 0xe6, 0xc5, 0xd1, 0x14, 0x7e, 0x01, 0x0f, 0x05,
        ];
        let data: Vec<u8> = (0..32u8).map(|i| i.wrapping_mul(73) ^ 0x3c).collect();
        let m = guest(&code, &data);
        assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(4));
        let (c, _) = checked(&code, &data, &|c| {
            c.reg[RSI] = DATA;
            for i in 0..16 {
                c.xmm[2 * i] = 0x8000_0001_ffff_fff0u64.wrapping_mul(i as u64 + 1);
                c.xmm[2 * i + 1] = 0x7fff_ffff_8000_0000u64.wrapping_add(i as u64 * 0x1111_1111);
            }
            c.ymm = [0x1111_2222_3333_4444; 32];
        });
        for (i, upper) in c.ymm.chunks(2).enumerate().take(8) {
            assert_eq!(upper, if matches!(i, 2 | 4 | 7) { [0, 0] } else { [0x1111_2222_3333_4444; 2] }, "the upper half of YMM{i}");
        }
    }

    #[test]
    fn a_block_that_runs_sse_marks_it_as_in_use() {
        // movaps xmm0, xmm1; syscall: an instruction of SSE's marks SSE's part of the
        // state as in use, by a block as by the interpreter (R114). And one of
        // general registers alone (mov eax, ebx; syscall) does not.
        for (code, marked) in [(&[0x0f, 0x28, 0xc1, 0x0f, 0x05][..], 2), (&[0x89, 0xd8, 0x0f, 0x05][..], 0)] {
            let mut m = guest(code, &[]);
            let mut jit = Jit::new(false, 1).unwrap();
            let mut c = Cpu::new(CODE, DATA + 4096);
            assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall));
            assert!(jit.stats.entered >= 1, "no block was run");
            assert_eq!(c.in_use, marked, "{code:02x?}");
        }
    }

    #[test]
    fn a_dead_flag_made_live_by_a_store_to_the_code_after_is_recorded_again() {
        // first: add eax, ebx; jmp second      (the add's flags die at `second`'s add)
        // second: add edx, 1; ... the program then writes `second`'s first instruction
        // into one that reads the carry (adc edx, 1 is 83 D2 01), and comes round.
        //  0  first:  add eax, ebx          01 d8
        //  2          jmp second            eb 00
        //  4  second: add edx, 1            83 c2 01    <- becomes adc edx, 1
        //  7          sub ecx, 1            83 e9 01
        // 10          je done               74 09
        // 12          mov byte [second + 1], 0xd2   c6 05 f2 ff ff ff d2
        // 19          jmp first             eb eb
        // 21  done:   syscall
        let code = [0x01, 0xd8, 0xeb, 0x00, 0x83, 0xc2, 0x01, 0x83, 0xe9, 0x01, 0x74, 0x09, 0xc6, 0x05, 0xf2, 0xff, 0xff, 0xff, 0xd2, 0xeb, 0xeb, 0x0f, 0x05];
        for check in [true, false] {
            let mut m = Mem::reserve().unwrap();
            m.map(CODE, 4096, R | W | X).unwrap();
            m.write_bytes(CODE, &code).unwrap();
            m.map(DATA, 4096, R | W).unwrap();
            let mut jit = Jit::new(check, 1).unwrap();
            // EAX + EBX carries every time: once `second` is ADC it adds two.
            let c = both(&mut jit, &mut m, CODE, &|c| {
                c.reg[RAX] = 0xffff_ffff;
                c.reg[RBX] = 0xffff_ffff;
                c.reg[crate::cpu::RCX] = 3;
            });
            assert_eq!(m.read_u8(CODE + 5), Ok(0xd2));
            assert_eq!(c.reg[RDX], 1 + 2 + 2);
        }
    }

    /// A program that ends by picking RDX on the carry, by way of `between`, with both
    /// ways then writing the flags afresh:
    ///      add eax, ebx; (between); jc two
    ///      add esi, edi; mov edx, 1; jmp end
    /// two: add esi, edi; mov edx, 2
    /// end: syscall
    fn carry_picked_after(between: &[u8]) -> Vec<u8> {
        let mut code = vec![0x01, 0xd8];
        code.extend(between);
        code.extend([0x72, 0x09, 0x01, 0xfe, 0xba, 1, 0, 0, 0, 0xeb, 0x07, 0x01, 0xfe, 0xba, 2, 0, 0, 0, 0x0f, 0x05]);
        code
    }

    #[test]
    fn flags_read_where_the_hosts_cannot_answer_are_recorded() {
        // The addition carries; whoever reads the carry must find it. In each of
        // these the jump on it cannot be answered by the host's flags of the
        // addition, so it reads the record, which must therefore have been written,
        // though both of the jump's ways write the flags again.
        let set = |c: &mut Cpu| {
            c.reg[RAX] = 0xffff_ffff;
            c.reg[RBX] = 2;
        };
        for between in [
            // A jump to the next instruction: the jump on carry begins another block.
            &[0xeb, 0x00][..],
            // A shift by CL (by nothing here): it keeps x86's flags but the host's
            // are no longer asked after it.
            &[0xd3, 0xe7][..],
            // A rotation, whose own flags are dead only if the carry is not read:
            // it is read, so the block ends before it.
            &[0xc1, 0xc7, 0x00][..],
            // A division, which tests its operands with the host's flags: the jump
            // after it is not answered by the addition's. (EDX:EAX is 1 after the
            // addition; by 2.)
            &[0xf7, 0xf3][..],
            // Sixty moves: the jump is past the end of what one block holds.
            &[0x89, 0xf7].repeat(70)[..],
        ] {
            let (c, _) = checked(&carry_picked_after(between), &[], &set);
            assert_eq!(c.reg[RDX], 2, "after {between:02x?}");
        }
        // The addition late in a block: 61 moves before it, three after, and the jump
        // on the carry falls past the 64 instructions a block holds, into the next.
        let mut late = [0x89, 0xf7].repeat(61);
        late.extend(carry_picked_after(&[0x89, 0xf7, 0x89, 0xf7, 0x89, 0xf7]));
        assert_eq!(checked(&late, &[], &set).0.reg[RDX], 2);
        // The addition the last instruction a block holds: the jump on its carry is
        // the next block's first, and no record may be left for it to write.
        let mut last = [0x89, 0xf7].repeat(63);
        last.extend(carry_picked_after(&[]));
        assert_eq!(checked(&last, &[], &set).0.reg[RDX], 2);
        // And answered in the block, no record of the first addition is needed: the
        // block goes on past the jump, and has one record, the second addition's.
        let direct = carry_picked_after(&[]);
        assert_eq!(shape(&direct, false), (5, 1));
        assert_eq!(checked(&direct, &[], &set).0.reg[RDX], 2);
    }

    #[test]
    fn code_read_to_leave_a_record_out_is_what_the_block_rests_on() {
        // As the test of dead flags made live, with `second` on the next host page
        // from `first` (which lies at the end of its own): the block at `first` has
        // no instruction on that page, only what it read there to leave its record
        // out. A store there must forget it all the same.
        //  first:  add eax, ebx; jmp second            at the end of a host page
        //  second: add edx, 1 (becomes adc edx, 1); sub ecx, 1; je done;
        //          mov byte [second + 1], 0xd2; jmp first;  done: syscall
        const SECOND: u64 = CODE + 0x4000;
        const FIRST: u64 = SECOND - 4;
        let first = [0x01, 0xd8, 0xeb, 0x00];
        let mut second = vec![0x83, 0xc2, 0x01, 0x83, 0xe9, 0x01, 0x74, 0x0c, 0xc6, 0x05, 0, 0, 0, 0, 0xd2, 0xe9, 0, 0, 0, 0, 0x0f, 0x05];
        second[10..14].copy_from_slice(&(1i32 - 15).to_le_bytes());
        second[16..20].copy_from_slice(&((FIRST as i64 - (SECOND as i64 + 20)) as i32).to_le_bytes());
        for check in [true, false] {
            let mut m = Mem::reserve().unwrap();
            m.map(CODE, 0x8000, R | W | X).unwrap();
            m.write_bytes(FIRST, &first).unwrap();
            m.write_bytes(SECOND, &second).unwrap();
            m.map(DATA, 4096, R | W).unwrap();
            assert_ne!(m.host_pages(FIRST, FIRST + 1), m.host_pages(SECOND, SECOND + 1));
            let mut jit = Jit::new(check, 1).unwrap();
            let c = both(&mut jit, &mut m, FIRST, &|c| {
                c.reg[RAX] = 0xffff_ffff;
                c.reg[RBX] = 0xffff_ffff;
                c.reg[crate::cpu::RCX] = 3;
            });
            assert_eq!(m.read_u8(SECOND + 1), Ok(0xd2));
            assert_eq!(c.reg[RDX], 1 + 2 + 2);
        }
    }

    #[test]
    fn a_record_left_for_the_jump_is_the_record() {
        // Each is followed at once by a jump on every condition in turn, and then by
        // SYSCALL, which reads the flags: so the record that was not written by the
        // instruction is written by the jump, on both ways, and must be the same.
        // Two registers; one register twice (where the second operand is lost and the
        // record cannot wait); constants of 8 and of 32 bits; at 32 and at 64 bits.
        let mut list: Vec<Vec<u8>> = Vec::new();
        for op in [0x01u8, 0x09, 0x21, 0x29, 0x31, 0x39, 0x85] {
            for modrm in [0xd8u8, 0xc0, 0xdb] {
                list.push(vec![op, modrm]);
                list.push(vec![0x48, op, modrm]);
                if op != 0x85 {
                    list.push(vec![op | 2, modrm]);
                    list.push(vec![0x48, op | 2, modrm]);
                }
            }
        }
        for field in [0u8, 1, 4, 5, 6, 7] {
            list.push(vec![0x83, 0xc0 | field << 3, 0xff]);
            list.push(vec![0x48, 0x83, 0xc0 | field << 3, 0x7f]);
            list.push(vec![0x81, 0xc0 | field << 3, 0x00, 0x00, 0x00, 0x80]);
            list.push(vec![0x48, 0x81, 0xc3 | field << 3, 0xff, 0xff, 0xff, 0x7f]);
        }
        list.push(vec![0xf7, 0xc0, 0x00, 0x00, 0x00, 0x80]); // test eax, 80000000h
        list.push(vec![0x48, 0xf7, 0xc3, 0x00, 0x00, 0x00, 0x80]); // test rbx, -80000000h
        let list: Vec<&[u8]> = list.iter().map(|v| v.as_slice()).collect();
        for (a, b) in [(0u64, 0u64), (1, u64::MAX), (0x7fff_ffff, 1), (0x8000_0000, 0x8000_0000), (0xffff_ffff, 0xffff_ffff), (1 << 63, 1 << 63), (0x7fff_ffff_ffff_ffff, 0x7fff_ffff_ffff_ffff), (0x1234_5678_9abc_def0, 0x0fed_cba9_8765_4321)] {
            under_every_condition(&list, &[], &|c| {
                c.reg[RAX] = a;
                c.reg[RBX] = b;
            });
        }
        // That it is left: a loop's compare and jump, the way back writing the flags
        // and the way on reading them, has its record on the way on only, so the
        // block is three host instructions shorter than with every record written
        // (written once, where exact writes it before the jump for both ways).
        //  0 again: add edx, 3; 3 cmp edx, ebx; 5 jne again; 7 syscall
        let m = guest(&[0x83, 0xc2, 0x03, 0x39, 0xda, 0x75, 0xf9, 0x0f, 0x05], &[]);
        let words = |exact| translate(&m, CODE, exact).unwrap().words.len();
        // The add's record is left out (dead at the compare), and the compare's is
        // written on the way on only. And since R015 the jump goes to the block's
        // start itself (one way out the fewer: nine instructions), and the constant 3
        // is carried by the ADD (one more): eleven fewer than with every record
        // written and every way a way out.
        assert_eq!(words(true) - words(false), 11);
        // The loop is: the look for a signal, add, cmp, the count, the jump back to
        // the look.
        let built = translate(&m, CODE, false).unwrap();
        assert_eq!(built.words[4], a64::b_cond(a64::Cond::Ne, -4));
    }

    #[test]
    fn a_loop_of_one_block_goes_round_in_generated_code() {
        // again: add edx, 3; xor esi, edx; sub ebx, 1; jne again; syscall. The jump
        // back goes to the block's start itself: one entry, and the count is every
        // round's.
        let code = [0x83, 0xc2, 0x03, 0x31, 0xd6, 0x83, 0xeb, 0x01, 0x75, 0xf6, 0x0f, 0x05];
        let rounds = 50_000u64;
        for check in [true, false] {
            let mut m = guest(&code, &[]);
            let mut jit = Jit::new(check, 1).unwrap();
            let c = both(&mut jit, &mut m, CODE, &|c| c.reg[RBX] = rounds);
            assert_eq!(c.reg[RDX], 3 * rounds);
            assert_eq!(c.steps, 4 * rounds + 1);
            assert_eq!(jit.stats.in_blocks, 4 * rounds);
            if !check {
                assert_eq!(jit.stats.entered, 1);
            }
        }
        // (The way back cannot need a record: everything from the block's start to
        // the instruction that set the flags is the block's own, which has no reader
        // of them before its last jump.)
    }

    #[test]
    fn the_hosts_flags_are_made_where_a_jump_asks_them_though_no_record_is() {
        // xor eax, ebx (and or, and sub with a constant); jz two; both ways then write
        // the flags afresh, so no record is written at all: but the jump asks the
        // host's flags, which the host's XOR and OR do not set by themselves.
        //      (op); jz two; add esi, edi; mov edx, 1; jmp end
        // two: add esi, edi; mov edx, 2;  end: syscall
        let tail = [0x74, 0x09, 0x01, 0xfe, 0xba, 1, 0, 0, 0, 0xeb, 0x07, 0x01, 0xfe, 0xba, 2, 0, 0, 0, 0x0f, 0x05];
        for (op, a, b, want) in [
            (&[0x31, 0xd8][..], 5u64, 5u64, 2u64),
            (&[0x31, 0xd8][..], 5, 4, 1),
            (&[0x09, 0xd8][..], 0, 0, 2),
            (&[0x09, 0xd8][..], 0, 8, 1),
            (&[0x48, 0x31, 0xd8][..], 1 << 40, 1 << 40, 2),
            (&[0x83, 0xe8, 0x05][..], 5, 0, 2),
            (&[0x83, 0xf8, 0x05][..], 6, 0, 1),
        ] {
            let mut code = op.to_vec();
            code.extend(tail);
            let (c, _) = checked(&code, &[], &|c| {
                c.reg[RAX] = a;
                c.reg[RBX] = b;
            });
            assert_eq!(c.reg[RDX], want, "{op:02x?} of {a:#x} and {b:#x}");
        }
    }

    #[test]
    fn the_a_register_and_a_constant() {
        // ADD, OR, AND, SUB, XOR, CMP and TEST of AL, AX, EAX and RAX with a
        // constant, in the short forms that name no register.
        let mut list: Vec<Vec<u8>> = Vec::new();
        for op in [0x04u8, 0x0c, 0x24, 0x2c, 0x34, 0x3c, 0xa8] {
            list.push(vec![op, 0x81]);
            list.push(vec![op, 0x7f]);
            list.push(vec![0x66, op | 1, 0x00, 0x80]);
            list.push(vec![op | 1, 0x01, 0x00, 0x00, 0x80]);
            list.push(vec![op | 1, 0xff, 0xff, 0xff, 0x7f]);
            list.push(vec![0x48, op | 1, 0x00, 0x00, 0x00, 0x80]);
            list.push(vec![0x48, op | 1, 0x05, 0x00, 0x00, 0x00]);
        }
        let list: Vec<&[u8]> = list.iter().map(|v| v.as_slice()).collect();
        for a in [0u64, 5, 0x7f, 0x80, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, 0x7fff_ffff_ffff_ffff, 1 << 63, u64::MAX, 0x1234_5678_8000_7f81] {
            under_every_condition(&list, &[], &|c| c.reg[RAX] = a);
        }
    }

    #[test]
    fn jumps_after_a_shift_and_a_multiplication_are_in_the_block() {
        // R075. Each of the jumps on zero and sign after a shift by a constant (SHL,
        // SHR, SAR of 32 and 64 bits), and on overflow and carry after MUL (32 and
        // 64), by blocks checked against the interpreter, with values that take each
        // way; and the jump in the block with the instruction before it.
        //   <first>; j<cc> +3; add edx, 1; add edx, 16; syscall
        let mut cases: Vec<Vec<u8>> = Vec::new();
        for first in [&[0xc1, 0xe8, 0x03][..], &[0x48, 0xc1, 0xe8, 0x3f], &[0xc1, 0xe0, 0x1f], &[0x48, 0xc1, 0xf8, 0x05], &[0xd1, 0xe8], &[0x48, 0xd1, 0xe0]] {
            for cc in [4u8, 5, 8, 9] {
                let mut v = first.to_vec();
                v.extend([0x70 | cc, 0x03, 0x83, 0xc2, 0x01, 0x83, 0xc2, 0x10, 0x0f, 0x05]);
                cases.push(v);
            }
        }
        for first in [&[0xf7, 0xe3][..], &[0x48, 0xf7, 0xe3]] {
            for cc in [0u8, 1, 2, 3] {
                let mut v = first.to_vec();
                v.extend([0x70 | cc, 0x03, 0x83, 0xc2, 0x01, 0x83, 0xc2, 0x10, 0x0f, 0x05]);
                cases.push(v);
            }
        }
        for code in &cases {
            for (a, b) in [(0u64, 0u64), (1, 1), (8, 3), (0x8000_0000, 2), (0xffff_ffff, 0xffff_ffff), (1 << 63, 2), (u64::MAX, 1), (7, 1 << 40)] {
                let set = |c: &mut Cpu| {
                    c.reg[RAX] = a;
                    c.reg[RBX] = b;
                    c.reg[RDX] = 0;
                };
                checked(code, &[], &set);
            }
            let m = guest(code, &[]);
            assert!(translate(&m, CODE, false).is_some_and(|b| b.starts.len() >= 2), "{code:02x?}: the jump is not in the block");
        }
    }

    #[test]
    fn conditions_read_by_setcc_and_cmovcc() {
        // After CMP, ADD and TEST of EAX and EBX (and of RAX and RBX): SETcc of DL, of
        // DH and of a byte of memory, CMOVcc of ECX and RCX from ESI, RSI and memory,
        // for every condition; then the flags are read again by a jump (so that the
        // record, too, is right after them).
        let mut list: Vec<Vec<u8>> = Vec::new();
        for first in [&[0x39u8, 0xd8][..], &[0x01, 0xd8], &[0x85, 0xd8], &[0x48, 0x39, 0xd8], &[0x48, 0x29, 0xd8], &[0x21, 0xd8]] {
            for cc in 0..16u8 {
                for then in [
                    vec![0x0f, 0x90 | cc, 0xc2],             // setcc dl
                    vec![0x0f, 0x90 | cc, 0xc6],             // setcc dh
                    vec![0x0f, 0x90 | cc, 0x46, 0x03],       // setcc byte [rsi + 3]
                    vec![0x0f, 0x40 | cc, 0xcf],             // cmovcc ecx, edi
                    vec![0x48, 0x0f, 0x40 | cc, 0xcf],       // cmovcc rcx, rdi
                    vec![0x0f, 0x40 | cc, 0x0e],             // cmovcc ecx, [rsi]
                    vec![0x48, 0x0f, 0x40 | cc, 0x4e, 0x08], // cmovcc rcx, [rsi + 8]
                ] {
                    let mut v = first.to_vec();
                    v.extend(then);
                    // What was set or moved is brought where the comparison sees it:
                    // mov [rsi + 16], rcx; mov [rsi + 24], rdx.
                    v.extend([0x48, 0x89, 0x4e, 0x10, 0x48, 0x89, 0x56, 0x18]);
                    list.push(v);
                }
            }
        }
        let list: Vec<&[u8]> = list.iter().map(|v| v.as_slice()).collect();
        let data: Vec<u8> = (1..=32).collect();
        for (a, b) in [(0u64, 0u64), (1, 2), (2, 1), (0x8000_0000, 1), (0xffff_ffff, 1), (0x7fff_ffff, 0xffff_ffff), (1 << 63, 1), (u64::MAX, u64::MAX)] {
            under_every_condition(&list, &data, &|c| {
                c.reg[RAX] = a;
                c.reg[RBX] = b;
                c.reg[crate::cpu::RCX] = 0x1111_2222_3333_4444;
                c.reg[RDX] = 0x5555_6666_7777_8888;
                c.reg[7] = 0x9999_aaaa_bbbb_cccc;
                c.reg[RSI] = DATA;
            });
        }
        // That they are in the block where the host's flags answer, and are not where
        // they do not (parity; after a shift, any condition but zero and sign: R075).
        let block_of = |code: &[u8]| {
            let m = guest(code, &[]);
            translate(&m, CODE, false).map(|b| b.starts.len())
        };
        assert_eq!(block_of(&[0x39, 0xd8, 0x0f, 0x94, 0xc2, 0x0f, 0x44, 0xcf, 0x0f, 0x05]), Some(3));
        assert_eq!(block_of(&[0x39, 0xd8, 0x0f, 0x9a, 0xc2, 0x0f, 0x05]), Some(1));
        assert_eq!(block_of(&[0xc1, 0xe0, 0x03, 0x0f, 0x94, 0xc2, 0x0f, 0x05]), Some(2));
        assert_eq!(block_of(&[0xc1, 0xe0, 0x03, 0x0f, 0x92, 0xc2, 0x0f, 0x05]), Some(1));
        // A block's first: with no record its flags are RFLAGS' (R260); parity is
        // still not the host's.
        assert_eq!(block_of(&[0x0f, 0x94, 0xc2, 0x0f, 0x05]), Some(1));
        assert_eq!(block_of(&[0x0f, 0x9a, 0xc2, 0x0f, 0x05]), None);
        // Read by the interpreter, they read the record: so an instruction before
        // them must have written it, though one after them writes the flags again.
        //   add eax, ebx; setp dl (parity: the host has none); add esi, edi; syscall
        //   add eax, ebx; setc dl, as the first instruction of the next block
        let set = |c: &mut Cpu| {
            c.reg[RAX] = 0xffff_ffff;
            c.reg[RBX] = 4;
        };
        let (c, _) = checked(&[0x01, 0xd8, 0x0f, 0x9a, 0xc2, 0x01, 0xfe, 0x0f, 0x05], &[], &set);
        assert_eq!(c.reg[RDX] & 0xff, 1);
        let mut late = [0x89, 0xf7].repeat(63);
        late.extend([0x01, 0xd8, 0x0f, 0x92, 0xc2, 0x01, 0xfe, 0x0f, 0x05]);
        let (c, _) = checked(&late, &[], &set);
        assert_eq!(c.reg[RDX] & 0xff, 1);
    }

    #[test]
    fn imul_and_its_flags() {
        // IMUL of two registers, of a register and memory, and by constants of 8 and
        // 32 bits, at 32 and 64 bits; under every condition.
        let list: &[&[u8]] = &[
            &[0x0f, 0xaf, 0xc3],                         // imul eax, ebx
            &[0x48, 0x0f, 0xaf, 0xc3],                   // imul rax, rbx
            &[0x0f, 0xaf, 0x06],                         // imul eax, [rsi]
            &[0x48, 0x0f, 0xaf, 0x06],                   // imul rax, [rsi]
            &[0x0f, 0xaf, 0xc0],                         // imul eax, eax
            &[0x6b, 0xc3, 0xfd],                         // imul eax, ebx, -3
            &[0x48, 0x6b, 0xc3, 0x7f],                   // imul rax, rbx, 127
            &[0x69, 0xc3, 0x00, 0x00, 0x01, 0x00],       // imul eax, ebx, 10000h
            &[0x48, 0x69, 0xc3, 0xff, 0xff, 0xff, 0x7f], // imul rax, rbx, 7fffffffh
            &[0x6b, 0x06, 0x07],                         // imul eax, [rsi], 7
            &[0x48, 0x69, 0x1e, 0x00, 0x00, 0x00, 0x80], // imul rbx, [rsi], -80000000h
            &[0x6b, 0xc0, 0x00],                         // imul eax, eax, 0
            // After a compare: a jump after the IMUL must not be answered by the
            // compare's flags in the host.
            &[0x39, 0xd8, 0x0f, 0xaf, 0xc3],
        ];
        for (a, b) in [(0u64, 0u64), (3, 5), (0xffff_ffff, 2), (0x1_0000, 0x1_0000), (0x8000_0000, 0xffff_ffff), (u64::MAX, u64::MAX), (1 << 62, 2), (1 << 63, u64::MAX), (0x7fff_ffff, 0x7fff_ffff), (0xb504_f333, 0xb504_f334)] {
            under_every_condition(list, &b.to_le_bytes(), &|c| {
                c.reg[RAX] = a;
                c.reg[RBX] = b;
                c.reg[RSI] = DATA;
            });
        }
    }

    #[test]
    fn a_block_begins_after_what_the_interpreter_ran_in_its_stead() {
        // again: add edx, 1; cpuid-free stand-in: add dx, 0x10 (16 bits with a
        // constant of 16 is translated now; use what is not: sahf, 9E); add edx, 2;
        // sub ebx, 1; jne again; syscall. SAHF is the interpreter's; what follows it
        // was the interpreter's too, up to the jump, until a block could begin there.
        //  0 again: add edx, 1      83 c2 01
        //  3        sahf            9e
        //  4        add edx, 2      83 c2 02
        //  7        sub ebx, 1      83 eb 01
        // 10        jne again       75 f4
        // 12        syscall
        let code = [0x83, 0xc2, 0x01, 0x9e, 0x83, 0xc2, 0x02, 0x83, 0xeb, 0x01, 0x75, 0xf4, 0x0f, 0x05];
        let rounds = 1000u64;
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 4).unwrap();
        let c = both(&mut jit, &mut m, CODE, &|c| c.reg[RBX] = rounds);
        assert_eq!(c.reg[RDX], 3 * rounds);
        assert_eq!(c.steps, 5 * rounds + 1);
        // All but SAHF itself ran in blocks, once the places had been arrived at four
        // times each (and four more for the place after SAHF, counted from when SAHF
        // was found to have no block).
        assert!(jit.stats.in_blocks >= 4 * (rounds - 12), "{} in blocks", jit.stats.in_blocks);
        assert!(jit.stats.in_blocks <= 4 * rounds);
        assert_eq!(jit.stats.blocks, 2);
        // And no block is made of what is arrived at fewer times than asked: the same
        // program for three rounds, with four arrivals asked.
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 4).unwrap();
        both(&mut jit, &mut m, CODE, &|c| c.reg[RBX] = 3);
        assert_eq!((jit.stats.blocks, jit.stats.in_blocks), (0, 0));
    }

    #[test]
    fn additions_and_subtractions_with_the_carry() {
        // ADC and SBB of ECX and EDX (RCX and RDX), of memory and with constants,
        // each after an instruction that leaves a carry the host's flags can say:
        // ADD, SUB, CMP of EAX and EBX, and AND (which leaves none). Under every
        // condition, so that the flags ADC and SBB themselves leave are read.
        let mut list: Vec<Vec<u8>> = Vec::new();
        for first in [&[0x01u8, 0xd8][..], &[0x29, 0xd8], &[0x39, 0xd8], &[0x21, 0xd8], &[0x48, 0x01, 0xd8], &[0x48, 0x39, 0xd8]] {
            for then in [
                &[0x11u8, 0xf9][..],                    // adc ecx, edi
                &[0x19, 0xf9],                          // sbb ecx, edi
                &[0x48, 0x11, 0xf9],                    // adc rcx, rdi
                &[0x48, 0x19, 0xf9],                    // sbb rcx, rdi
                &[0x13, 0x0e],                          // adc ecx, [rsi]
                &[0x48, 0x1b, 0x0e],                    // sbb rcx, [rsi]
                &[0x11, 0x3e],                          // adc [rsi], edi
                &[0x48, 0x19, 0x7e, 0x08],              // sbb [rsi + 8], rdi
                &[0x83, 0xd1, 0xff],                    // adc ecx, -1
                &[0x48, 0x83, 0xd9, 0x00],              // sbb rcx, 0
                &[0x48, 0x83, 0xd1, 0x00],              // adc rcx, 0
                &[0x81, 0xd9, 0xff, 0xff, 0xff, 0x7f],  // sbb ecx, 7fffffffh
                &[0x15, 0x05, 0x00, 0x00, 0x00],        // adc eax, 5
                &[0x48, 0x1d, 0x05, 0x00, 0x00, 0x00],  // sbb rax, 5
                &[0x11, 0xc9],                          // adc ecx, ecx
                &[0x48, 0x19, 0xc9],                    // sbb rcx, rcx
                &[0x11, 0xf9, 0x11, 0xfa],              // adc ecx, edi; adc edx, edi (a chain)
            ] {
                let mut v = first.to_vec();
                v.extend(then);
                // What memory came to is brought where the comparison sees it.
                v.extend([0x4c, 0x8b, 0x06, 0x4c, 0x8b, 0x4e, 0x08]);
                list.push(v);
            }
        }
        let list: Vec<&[u8]> = list.iter().map(|v| v.as_slice()).collect();
        let data = [0xffu8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
        for (a, b, c, d) in [
            (1u64, 2u64, 0u64, 0u64),
            (0xffff_ffff, 1, 0xffff_ffff, 0),
            (0xffff_ffff, 1, 0x7fff_ffff, 0x8000_0000),
            (0, 1, 0, 0xffff_ffff),
            (u64::MAX, 1, u64::MAX, 0),
            (0, 1, 1 << 63, u64::MAX),
            (5, 5, 0x7fff_ffff_ffff_ffff, 0),
            (0x8000_0000, 0x8000_0000, 0x1234_5678, 0xedcb_a987),
        ] {
            under_every_condition(&list, &data, &|cpu| {
                cpu.reg[RAX] = a;
                cpu.reg[RBX] = b;
                cpu.reg[crate::cpu::RCX] = c;
                cpu.reg[7] = d;
                cpu.reg[RSI] = DATA;
            });
        }
        // Where the host's flags do not say what the carry is, it is taken from the
        // record if the record says its carry was given, and the instruction is left
        // to the interpreter from inside the block if not (R043; before, the block
        // ended before it): at a block's start, and after a shift.
        let block_of = |code: &[u8]| {
            let m = guest(code, &[]);
            translate(&m, CODE, false).map(|b| b.starts.len())
        };
        assert_eq!(block_of(&[0x11, 0xf9, 0x0f, 0x05]), Some(1));
        assert_eq!(block_of(&[0xc1, 0xe0, 0x03, 0x11, 0xf9, 0x0f, 0x05]), Some(2));
        assert_eq!(block_of(&[0x01, 0xd8, 0x11, 0xf9, 0x0f, 0x05]), Some(2));
        // And there it reads the record, which the instruction before must then have
        // written: an addition that is a block's last instruction, the ADC the next
        // block's first.
        let mut late = [0x89, 0xf7].repeat(63);
        late.extend([0x01, 0xd8, 0x11, 0xf9, 0x0f, 0x05]);
        let (c, _) = checked(&late, &[], &|c| {
            c.reg[RAX] = 0xffff_ffff;
            c.reg[RBX] = 1;
            c.reg[crate::cpu::RCX] = 10;
            c.reg[RSI] = 20;
        });
        // (The moves made EDI of ESI.) 10 + 20 + the carry is 31, of odd parity; RCX
        // itself is the SYSCALL's by now, and the flags are what it left in R11.
        assert_eq!(c.reg[11] & 4, 0);
    }

    #[test]
    fn multiplication_and_division_with_one_operand() {
        // MUL and IMUL of EBX, RBX and memory; under every condition (their flags).
        let muls: &[&[u8]] = &[
            &[0xf7, 0xe3],
            &[0xf7, 0xeb],
            &[0x48, 0xf7, 0xe3],
            &[0x48, 0xf7, 0xeb],
            &[0xf7, 0x26],
            &[0x48, 0xf7, 0x2e],
            &[0x48, 0xf7, 0xe0], // mul rax
            &[0xf7, 0xea],       // imul edx
            // After a compare: a jump after the MUL is not answered by the compare.
            &[0x39, 0xd8, 0xf7, 0xe3],
        ];
        for (a, b, d) in [(0u64, 0u64, 7u64), (3, 5, 0), (0xffff_ffff, 0xffff_ffff, 1), (u64::MAX, u64::MAX, 2), (1 << 63, 2, 3), (0x1_0000_0001, 0xffff_ffff_0000_0001, 0x8000_0000), (0x7fff_ffff, 0x7fff_ffff, u64::MAX), (0x8000_0000, 0xffff_ffff, 5)] {
            under_every_condition(muls, &b.to_le_bytes(), &|c| {
                c.reg[RAX] = a;
                c.reg[RBX] = b;
                c.reg[RDX] = d;
                c.reg[RSI] = DATA;
            });
        }
        // DIV and IDIV, where they do not fault: by a register and by memory, the
        // dividend's upper half nothing, the lower's sign, and something else that
        // still leaves a quotient that fits (the interpreter's, come back from).
        let divs: &[&[u8]] = &[
            &[0xf7, 0xf3],       // div ebx
            &[0xf7, 0xfb],       // idiv ebx
            &[0x48, 0xf7, 0xf3], // div rbx
            &[0x48, 0xf7, 0xfb], // idiv rbx
            &[0xf7, 0x36],       // div dword [rsi]
            &[0x48, 0xf7, 0x3e], // idiv qword [rsi]
            // And the flags of a compare before are still there after.
            &[0x39, 0xdf, 0xf7, 0xf3],
            &[0x39, 0xdf, 0x48, 0xf7, 0xfb],
        ];
        for (a, d, b) in [
            (100u64, 0u64, 7u64),
            (0xffff_ffff, 0, 0xffff_ffff),
            (u64::MAX, 0, 1 << 40),
            (5, 0, 0x7fff_ffff),
            // Negative by positive and by negative (the sign in the upper half).
            ((-100i64) as u64, u64::MAX, 7),
            ((-100i64) as u64, u64::MAX, (-7i64) as u64),
            (100, 0, (-7i64) as u64 & 0x7fff_ffff_ffff_ffff),
            // An upper half that is neither nothing nor the sign: 32 bits take it as
            // part of the dividend; 64 bits leave it to the interpreter.
            (0, 1, 0x4000_0000_0000_0000),
            (0x10, 3, 0x7fff_ffff_ffff_ffff),
            (0x8000_0000, 0x3fff_ffff, 0x7fff_ffff_ffff_ffff),
        ] {
            // Only where the interpreter does not fault for any of the forms.
            let fits = |code: &[u8]| {
                let mut whole = code.to_vec();
                whole.extend([0x0f, 0x05]);
                let mut m = guest(&whole, &b.to_le_bytes());
                let mut c = Cpu::new(CODE, DATA + 4096);
                (c.reg[RAX], c.reg[RDX], c.reg[RBX], c.reg[7], c.reg[RSI]) = (a, d, b, 3, DATA);
                loop {
                    match cpu::step(&mut c, &mut m) {
                        Ok(Step::Syscall) => return true,
                        Ok(_) => {}
                        Err(_) => return false,
                    }
                }
            };
            let ok: Vec<&[u8]> = divs.iter().copied().filter(|d| fits(d)).collect();
            assert!(!ok.is_empty(), "no form divides {d:#x}:{a:#x} by {b:#x}");
            under_every_condition(&ok, &b.to_le_bytes(), &|c| {
                c.reg[RAX] = a;
                c.reg[RDX] = d;
                c.reg[RBX] = b;
                c.reg[7] = 3;
                c.reg[RSI] = DATA;
            });
        }
        // Where x86 faults, the block leaves the division to the interpreter, which
        // faults: by zero; a quotient too large; the most negative number by -1.
        // The instruction before is done and counted, the division is not.
        for (code, a, d, b) in [
            (&[0x83u8, 0xc7, 0x01, 0xf7, 0xf3, 0x0f, 0x05][..], 5u64, 0u64, 0u64),
            (&[0x83, 0xc7, 0x01, 0x48, 0xf7, 0xfb, 0x0f, 0x05], 5, 0, 0),
            (&[0x83, 0xc7, 0x01, 0xf7, 0xf3, 0x0f, 0x05], 0, 5, 5),
            (&[0x83, 0xc7, 0x01, 0x48, 0xf7, 0xf3, 0x0f, 0x05], 0, 5, 5),
            (&[0x83, 0xc7, 0x01, 0xf7, 0xfb, 0x0f, 0x05], 0x8000_0000, 0xffff_ffff, 0xffff_ffff),
            (&[0x83, 0xc7, 0x01, 0x48, 0xf7, 0xfb, 0x0f, 0x05], 1 << 63, u64::MAX, u64::MAX),
        ] {
            let mut m = guest(code, &[]);
            let mut jit = Jit::new(false, 1).unwrap();
            let mut c = Cpu::new(CODE, DATA + 4096);
            (c.reg[RAX], c.reg[RDX], c.reg[RBX]) = (a, d, b);
            let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("{code:02x?} went on") };
            assert_eq!(stop, Stop::Divide, "{code:02x?}");
            assert_eq!((c.rip, c.steps, c.reg[7], c.reg[RAX], c.reg[RDX]), (CODE + 3, 1, 1, a, d));
        }
    }

    #[test]
    fn small_shifts_second_bytes_and_bswap() {
        // SHL, SHR, SAR (and SAL) of AL, AH, AX by constants and by one, under every
        // condition.
        let mut list: Vec<Vec<u8>> = Vec::new();
        for field in [4u8, 5, 6, 7] {
            for n in [0u8, 1, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 0xff] {
                list.push(vec![0xc0, 0xc0 | field << 3, n]); // al
                list.push(vec![0xc0, 0xc4 | field << 3, n]); // ah
                list.push(vec![0x66, 0xc1, 0xc0 | field << 3, n]); // ax
            }
            list.push(vec![0xd0, 0xc0 | field << 3]);
            list.push(vec![0xd0, 0xc4 | field << 3]);
            list.push(vec![0x66, 0xd1, 0xc0 | field << 3]);
        }
        let list: Vec<&[u8]> = list.iter().map(|v| v.as_slice()).collect();
        for a in [0u64, 0x1234_5678_9abc_8001, 0xffff_ffff_ffff_7f80, 0x80ff, 0x4040, 0x01fe] {
            under_every_condition(&list, &[], &|c| c.reg[RAX] = a);
        }
        // That they are in blocks, and not the interpreter's doing what is compared:
        // shr dl, 3; sar ax, 7; shl ah, 1, each with the SYSCALL after it not.
        for code in [&[0xc0u8, 0xea, 0x03, 0x0f, 0x05][..], &[0x66, 0xc1, 0xf8, 0x07, 0x0f, 0x05], &[0xd0, 0xe4, 0x0f, 0x05]] {
            let m = guest(code, &[]);
            assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(1), "{code:02x?}");
        }
        // MOVZX and MOVSX from AH, CH, DH, BH; BSWAP of 32 and of 64 bits.
        let set = |c: &mut Cpu| {
            c.reg[RAX] = 0x1122_3344_5566_8f88;
            c.reg[RBX] = 0x0102_0304_0506_7f08;
        };
        let run = |code: &[u8]| {
            let mut whole = code.to_vec();
            whole.extend([0x0f, 0x05]);
            checked(&whole, &[], &set).0.reg[RDX]
        };
        assert_eq!(run(&[0x0f, 0xb6, 0xd4]), 0x8f); // movzx edx, ah
        assert_eq!(run(&[0x0f, 0xb6, 0xd7]), 0x7f); // movzx edx, bh
        assert_eq!(run(&[0x0f, 0xbe, 0xd4]), 0xffff_ff8f); // movsx edx, ah
        assert_eq!(run(&[0x0f, 0xbe, 0xd7]), 0x7f); // movsx edx, bh
        assert_eq!(run(&[0x66, 0x90, 0x89, 0xc2, 0x0f, 0xca]), 0x888f_6655); // mov edx, eax; bswap edx
        assert_eq!(run(&[0x48, 0x89, 0xc2, 0x48, 0x0f, 0xca]), 0x888f_6655_4433_2211); // bswap rdx
        assert_eq!(run(&[0x48, 0x89, 0xda, 0x49, 0x89, 0xd0, 0x49, 0x0f, 0xc8, 0x4c, 0x89, 0xc2]), 0x087f_0605_0403_0201); // bswap r8
    }

    #[test]
    fn a_block_goes_on_past_conditional_jumps() {
        // Two jumps on one compare, every pair of conditions:
        //      cmp eax, ebx; jcc1 one; jcc2 two; mov edx, 1; jmp end
        // one: mov edx, 2; jmp end
        // two: mov edx, 3
        // end: syscall
        // Whichever way is gone, RDX, the flags (read by the SYSCALL) and the count of
        // instructions must be the interpreter's.
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for first in [&[0x39u8, 0xd8][..], &[0x48, 0x39, 0xd8], &[0x01, 0xd8], &[0x85, 0xd8], &[0x83, 0xe8, 0x01]] {
            for c1 in 0..16u8 {
                for c2 in 0..16u8 {
                    programs.push(CODE + code.len() as u64);
                    code.extend(first);
                    code.extend([0x70 | c1, 9, 0x70 | c2, 14, 0xba, 1, 0, 0, 0, 0xeb, 12, 0xba, 2, 0, 0, 0, 0xeb, 5, 0xba, 3, 0, 0, 0, 0x0f, 0x05]);
                }
            }
        }
        let mut seen = [0u32; 4];
        for check in [true, false] {
            let mut m = guest(&code, &[]);
            let mut jit = Jit::new(check, 1).unwrap();
            for (a, b) in [(1u64, 1u64), (1, 2), (2, 1), (0x8000_0000, 1), (0, 0xffff_ffff), (0x7fff_ffff, 0x8000_0000)] {
                for &rip in &programs {
                    let c = both(&mut jit, &mut m, rip, &|c| {
                        c.reg[RAX] = a;
                        c.reg[RBX] = b;
                    });
                    seen[c.reg[RDX] as usize] += 1;
                }
            }
        }
        // All three ends were come to, often.
        assert!(seen[1] > 500 && seen[2] > 500 && seen[3] > 500, "{seen:?}");
        // The block is the compare, both jumps, the move and the jump to the end:
        // five instructions, where it was two.
        assert_eq!(shape(&code[..27], false).0, 5);
        assert_eq!(shape(&code[..27], true).0, 2);
    }

    #[test]
    fn what_comes_after_a_jump_gone_past_is_counted_and_faults_where_it_is() {
        //  0 again: add edx, 1
        //  3        cmp edx, 5
        //  6        je out            (taken once, the fifth time round)
        //  8        mov [rsi], edx    (a store: to nowhere the third time round)
        // 10        sub ebx, 1
        // 13        jne again
        // 15        syscall
        // 17 out:   mov eax, 7; syscall
        let code = [0x83, 0xc2, 0x01, 0x83, 0xfa, 0x05, 0x74, 0x09, 0x89, 0x16, 0x83, 0xeb, 0x01, 0x75, 0xf1, 0x0f, 0x05, 0xb8, 7, 0, 0, 0, 0x0f, 0x05];
        // Taken the fifth time: four whole rounds of six, then three, and two at `out`.
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE, &|c| {
            c.reg[RBX] = 100;
            c.reg[RSI] = DATA;
        });
        assert_eq!((c.reg[RAX], c.reg[RDX], c.steps), (7, 5, 4 * 6 + 3 + 2));
        assert_eq!(m.read_u32(DATA), Ok(4));
        // Never taken: three rounds of six, and the SYSCALL.
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let c = both(&mut jit, &mut m, CODE, &|c| {
            c.reg[RBX] = 3;
            c.reg[RSI] = DATA;
        });
        assert_eq!((c.reg[RDX], c.steps), (3, 19));
        // A fault after the jump that was gone past: RIP on the store, the three
        // instructions before it counted, the flags the compare's.
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let mut c = Cpu::new(CODE, DATA + 4096);
        c.reg[RBX] = 100;
        c.reg[RSI] = 0x90_0000;
        let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
        assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(0x90_0000, Access::Write)));
        assert_eq!((c.rip, c.steps, c.reg[RDX]), (CODE + 8, 3, 1));
    }

    #[test]
    fn a_jump_after_a_loops_own_jump_is_another_blocks() {
        // again: add edx, 1; cmp edx, ebx; jne again; je two; add esi, edi; mov edx, 1;
        // jmp end; two: add esi, edi; mov edx, 2; end: syscall
        // The loop's jump goes to its own block's start and ends the block. The jump
        // after it is the next block's first, has no flags of the host's, and reads
        // the compare's record: which must be there, though both of that jump's ways
        // write the flags again. (Equal when the loop is left: `two`.)
        let code = [0x83, 0xc2, 0x01, 0x39, 0xda, 0x75, 0xf9, 0x74, 0x09, 0x01, 0xfe, 0xba, 1, 0, 0, 0, 0xeb, 0x07, 0x01, 0xfe, 0xba, 2, 0, 0, 0, 0x0f, 0x05];
        let (c, _) = checked(&code, &[], &|c| c.reg[RBX] = 40);
        assert_eq!(c.reg[RDX], 2);
        assert_eq!(shape(&code, false).0, 3);
    }
    // ---- SSE in blocks (ADR 0015) ----------------------------------------------------------

    /// R019's operands as doubles: numbers, zeros of both signs, infinities, two that
    /// are not numbers and quiet, two that signal, and what does not fit an integer.
    fn doubles() -> Vec<u64> {
        let mut v: Vec<u64> = [
            1.0f64, 2.0, 0.0, -0.0, -1.0, 0.1, 0.3, 3e9, -3e9, 1e19, -1e19, 2147483647.0, 2147483647.5, 2147483648.0,
            -2147483648.0, -2147483648.9, -2147483649.0, 9.3e18, 5e-324, f64::MAX, f64::INFINITY, f64::NEG_INFINITY,
        ]
        .iter()
        .map(|d| d.to_bits())
        .collect();
        v.extend([0x7ff8_0000_0000_0001, 0x7ff8_0000_0000_0002, 0x7ff0_0000_0000_0001, 0xfff0_0000_0000_0002]);
        v
    }

    /// And as singles, in the low half of a register whose upper half is something.
    fn singles() -> Vec<u64> {
        let mut v: Vec<u64> = [
            1.0f32, 2.0, 0.0, -0.0, -1.0, 0.1, 0.3, 3e9, -3e9, 1e19, -1e19, 2147483520.0, 2147483648.0, -2147483648.0,
            16777216.0, 1e-45, f32::MAX, f32::INFINITY, f32::NEG_INFINITY,
        ]
        .iter()
        .map(|f| f.to_bits() as u64)
        .collect();
        v.extend([0x7fc0_0001, 0x7fc0_0002, 0x7f80_0001, 0xff80_0002]);
        v.iter().map(|x| x | 0xabcd_ef01 << 32).collect()
    }

    /// Runs each of `list` (an instruction or a few, of which `.1` are to be in its
    /// block; SYSCALL is added) from each of `cases` beginnings, by blocks each
    /// checked and by blocks joined, held to the interpreter. `data(case)` begins the
    /// page at `DATA`. How many blocks were run to their ends and checked comes back.
    fn sse(list: &[(Vec<u8>, usize)], cases: usize, data: &dyn Fn(usize) -> Vec<u8>, set: &dyn Fn(usize, &mut Cpu)) -> u64 {
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for (ins, n) in list {
            let whole = [&ins[..], &[0x0f, 0x05]].concat();
            assert_eq!(shape(&whole, true).0, *n, "{ins:02x?} is not all in a block");
            programs.push(CODE + code.len() as u64);
            code.extend(whole);
        }
        let mut checked = 0;
        for check in [true, false] {
            let mut m = guest(&code, &[]);
            let mut jit = Jit::new(check, 1).unwrap();
            for case in 0..cases {
                for &rip in &programs {
                    m.write_bytes(DATA, &data(case)).unwrap();
                    both(&mut jit, &mut m, rip, &|c| set(case, c));
                }
            }
            if check {
                checked = jit.stats.checked;
            }
        }
        checked
    }

    /// Every XMM register something of its own, so that a wrong one shows.
    fn fill_xmm(c: &mut Cpu) {
        for i in 0..32 {
            c.xmm[i] = 0x0101_0101_0101_0101 * (i as u64 + 1) ^ 0x8000_0000_0000_00ff << (i % 7);
        }
    }

    #[test]
    fn the_arithmetic_of_floats_is_the_interpreters_whatever_the_operands() {
        // op xmm1, xmm2 and op xmm1, [rsi]: the root, the sum, the product, the
        // difference, the smaller, the quotient, the larger; of doubles and of singles.
        for (pre, values) in [(0xf2u8, doubles()), (0xf3, singles())] {
            let mut list = Vec::new();
            for op in [0x51u8, 0x58, 0x59, 0x5c, 0x5d, 0x5e, 0x5f] {
                list.push((vec![pre, 0x0f, op, 0xca], 1));
                list.push((vec![pre, 0x0f, op, 0x0e], 1));
            }
            let n = values.len();
            let checked = sse(&list, n * n, &|case| values[case % n].to_le_bytes().to_vec(), &|case, c| {
                fill_xmm(c);
                c.xmm[2] = values[case / n];
                c.xmm[4] = values[case % n];
                c.reg[RSI] = DATA;
            });
            // Most of them were the block's from end to end: what is a number.
            assert!(checked as usize > list.len() * n * n / 2, "{checked} of {}", list.len() * n * n);
        }
    }

    #[test]
    fn a_result_that_is_not_a_number_is_made_in_place_or_left_to_the_interpreter() {
        // subsd xmm1, xmm2 and subpd xmm1, xmm2 (made in place, R298 and R303) and
        // haddpd xmm1, xmm2 (left to the interpreter), each before a syscall.
        for (pre, op, in_place) in [(0xf2u8, 0x5c, true), (0x66, 0x5c, true), (0x66, 0x7c, false)] {
            let code = [pre, 0x0f, op, 0xca, 0x0f, 0x05];
            for (a, b, want, in_block) in [
                (3.0f64.to_bits(), 1.0f64.to_bits(), 2.0f64.to_bits(), 1),
                // Infinity less infinity: x86's has the sign set, the host's has not.
                (f64::INFINITY.to_bits(), f64::INFINITY.to_bits(), 0xfff8_0000_0000_0000, 0),
                // Quiet and signalling: x86 gives the first, the host the one that signals.
                (0x7ff8_0000_0000_0001, 0xfff0_0000_0000_0002, 0x7ff8_0000_0000_0001, 0),
            ] {
                let mut m = guest(&code, &[]);
                let mut jit = Jit::new(true, 1).unwrap();
                let c = both(&mut jit, &mut m, CODE, &|c| {
                    // (The horizontal one takes the second from the first's own.)
                    (c.xmm[2], c.xmm[3]) = if op == 0x7c { (a, b ^ 1 << 63) } else { (a, 7) };
                    (c.xmm[4], c.xmm[5]) = (b, 7);
                });
                if op != 0x7c {
                    // (The packed one takes 7 from 7 above.)
                    assert_eq!((c.xmm[2], c.xmm[3]), (want, if pre == 0x66 { 0 } else { 7 }));
                }
                assert_eq!(c.steps, 2);
                // The block was entered either way; where what is not a number leaves, it
                // ran to its end only for the number.
                let in_block = if in_place { 1 } else { in_block };
                assert_eq!((jit.stats.entered, jit.stats.checked, jit.stats.in_blocks), (1, in_block, in_block));
            }
        }
    }

    #[test]
    fn a_comparison_of_what_is_not_a_number_is_made_as_x86_makes_it_without_leaving() {
        // (R308.) VCMPPD, VCMPPS, VCMPSD and VCMPSS of all 32 kinds, at 128 bits
        // and at 256: of registers every way they can be one, of the upper eight,
        // and with the operand in memory; over numbers, a zero, an infinity, and
        // quiet and signalling "not a number", different in each element. Held to
        // the interpreter (the registers whole, MXCSR), and none leaves for it.
        let doubles = [1.0, 2.0, f64::NAN, f64::from_bits(0x7ff0_0000_0000_0001), -0.0, f64::INFINITY];
        let singles = [1.0, 2.0, f32::NAN, f32::from_bits(0x7f80_0001), -0.0, f32::INFINITY];
        let n = doubles.len();
        // A register's four words with value `i` in element `at` (of four doubles,
        // or of eight singles) and the dull number `dull` in the others.
        let words = |double: bool, i: usize, at: usize, dull: f32| -> [u64; 4] {
            if double {
                [0, 1, 2, 3].map(|e| if e == at { doubles[i].to_bits() } else { (dull as f64).to_bits() })
            } else {
                let one = |e: usize| if e == at { singles[i].to_bits() as u64 } else { dull.to_bits() as u64 };
                [0, 1, 2, 3].map(|e| one(2 * e + 1) << 32 | one(2 * e))
            }
        };
        for double in [true, false] {
            let mut code = Vec::new();
            let mut programs = Vec::new();
            for kind in 0..32u8 {
                for (packed, long) in [(true, false), (true, true), (false, false)] {
                    for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (9, 10, Ok(11)), (1, 2, Err(8))] {
                        programs.push(CODE + code.len() as u64);
                        let mut ins = vexg(1, if packed { double as u8 } else { 2 + double as u8 }, false, 0xc2, reg, v, rm);
                        ins[2] |= (long as u8) << 2;
                        code.extend(ins);
                        code.extend([kind, 0x0f, 0x05]);
                    }
                }
            }
            let places = if double { 4 } else { 8 };
            let mut m = guest(&code, &[0; 48]);
            let mut jit = Jit::new(false, 1).unwrap();
            let mut checking = Jit::new(true, 1).unwrap();
            for (a, b) in (0..n).flat_map(|a| (0..n).map(move |b| (a, b))) {
                // Each element in turn, the first operand's and the second's; and
                // with the checks, the two in the same one and in neighbours.
                for (at_a, at_b) in (0..places).flat_map(|x| (0..places).map(move |y| (x, y))) {
                    let (first, second) = (words(double, a, at_a, 1.5), words(double, b, at_b, 2.5));
                    for (k, w) in second.iter().enumerate() {
                        m.write_bytes(DATA + 8 + 8 * k as u64, &w.to_le_bytes()).unwrap();
                    }
                    let near = at_a == at_b || at_a + 1 == at_b;
                    for jit in [Some(&mut jit), near.then_some(&mut checking)].into_iter().flatten() {
                        for &rip in &programs {
                            both(jit, &mut m, rip, &|cpu| {
                                for (r, w) in [(1, first), (2, second), (3, first), (9, second), (10, first), (11, second)] {
                                    (cpu.xmm[2 * r], cpu.xmm[2 * r + 1], cpu.ymm[2 * r], cpu.ymm[2 * r + 1]) = (w[0], w[1], w[2], w[3]);
                                }
                                cpu.reg[RSI] = DATA;
                            });
                        }
                    }
                }
            }
            for jit in [&jit, &checking] {
                assert!(jit.stats.entered as usize >= programs.len(), "{} of {}", jit.stats.entered, programs.len());
                assert_eq!(jit.stats.left_for_interpreter, 0);
            }
        }
        // Said outright, of vcmppd xmm1, xmm2, xmm3: less, quietly (17), of a number
        // and a quiet one is no and says nothing; not less, quietly (21), is yes;
        // equal with the signal (16) is no and says an invalid operation; and of a
        // signalling one the quiet kind says it too.
        let (q, s) = (f64::NAN.to_bits(), 0x7ff0_0000_0000_0001u64);
        for (kind, y, want, invalid) in [(17u8, q, 0, 0), (21, q, u64::MAX, 0), (16, q, 0, 1), (17, s, 0, 1), (8, q, u64::MAX, 0), (31, q, u64::MAX, 1)] {
            let code = [vexg(1, 1, false, 0xc2, 1, 2, Ok(3)), vec![kind, 0x0f, 0x05]].concat();
            let (c, _) = checked(&code, &[], &|c| {
                (c.xmm[4], c.xmm[5]) = (1.0f64.to_bits(), 1.0f64.to_bits());
                (c.xmm[6], c.xmm[7]) = (y, 2.0f64.to_bits());
            });
            // (The upper element: one and two.)
            let of_numbers = if matches!(kind, 17 | 31) { u64::MAX } else { 0 };
            assert_eq!((c.xmm[2], c.xmm[3], c.mxcsr & 1), (want, of_numbers, invalid), "{kind}");
        }
    }

    #[test]
    fn an_fma_of_what_is_not_a_number_is_made_as_x86_makes_it_without_leaving() {
        // (R306.) vfmadd231 xmm1, xmm2, xmm3 of every element at 128 bits and at
        // 256, and of one number: XMM2 by XMM3 and XMM1 added. What is not a number
        // comes out of the two multiplied before the addend, made quiet; nothing
        // times infinity is an invalid operation with an addend that is a number,
        // and says nothing with one that is none and quiet.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let (one, inf) = (1.0f64.to_bits(), f64::INFINITY.to_bits());
        let (q1, q2, q3) = (0x7ff8_0000_0000_0001u64, 0xfff8_0000_0000_0002u64, 0x7ffc_0000_0000_0003u64);
        let (s1, s3) = (0xfff0_0000_0000_0011u64, 0x7ff0_0000_0000_0013u64);
        for (z, x, y, want, invalid) in [
            (q1, 0, inf, q1, 0),
            (q1, inf, 0, q1, 0),
            (one, 0, inf, 0xfff8_0000_0000_0000, 1),
            (inf, inf, one | 1 << 63, 0xfff8_0000_0000_0000, 1),
            (q1, q2, q3, q2, 0),
            (q1, one, q3, q3, 0),
            (q1, q2, s3, q2, 1),
            (s1, one, one, s1 | 1 << 51, 1),
            (s1, 0, inf, s1 | 1 << 51, 1),
            (one, s3, q2, s3 | 1 << 51, 1),
            (one, one, q3, q3, 0),
            (q1, one, one, q1, 0),
        ] {
            for (op, long) in [(0xb8u8, false), (0xb8, true), (0xb9, false)] {
                let mut ins = vexg(2, 1, true, op, 1, 2, Ok(3));
                ins[2] |= (long as u8) << 2;
                let code = [ins, vec![0x0f, 0x05]].concat();
                // The others' turn to be what is not a number: in the upper half.
                for upper in [false, true] {
                    if upper && !long {
                        continue;
                    }
                    let mut m = guest(&code, &[]);
                    let mut jit = Jit::new(true, 1).unwrap();
                    jit.given_up = no_runs(&code);
                    let c = both(&mut jit, &mut m, CODE, &|c| {
                        for (r, w) in [(1, z), (2, x), (3, y)] {
                            let dull = [3.0f64, 2.0, 5.0][r - 1].to_bits();
                            (c.xmm[2 * r], c.xmm[2 * r + 1], c.ymm[2 * r], c.ymm[2 * r + 1]) = if upper { (dull, dull, dull, w) } else { (w, dull, dull, dull) };
                        }
                    });
                    let made = 13.0f64.to_bits();
                    let all = [c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]];
                    let expected = match (op, long, upper) {
                        (0xb9, _, _) => [want, 3.0f64.to_bits(), 0, 0],
                        (_, false, _) => [want, made, 0, 0],
                        (_, true, false) => [want, made, made, made],
                        (_, true, true) => [made, made, made, want],
                    };
                    assert_eq!((all, c.mxcsr & 1), (expected, invalid), "{op:#x} {long} {upper}: {z:#x} {x:#x} {y:#x}");
                    assert_eq!((jit.stats.entered, jit.stats.in_blocks, jit.stats.left_for_interpreter), (1, 1, 0), "{op:#x} {long}: {z:#x} {x:#x} {y:#x}");
                }
            }
        }
        // VFMADDSUB with such an addend is the interpreter's still; with one of the
        // two multiplied, it is made in the block: vfmaddsub231pd ymm1, ymm2, ymm3.
        for (r, left) in [(1usize, 1), (2, 0)] {
            let mut ins = vexg(2, 1, true, 0xb6, 1, 2, Ok(3));
            ins[2] |= 4;
            let code = [ins, vec![0x0f, 0x05]].concat();
            let mut m = guest(&code, &[]);
            let mut jit = Jit::new(true, 1).unwrap();
            jit.given_up = no_runs(&code);
            let c = both(&mut jit, &mut m, CODE, &|c| {
                for i in 1..4 {
                    (c.xmm[2 * i], c.xmm[2 * i + 1], c.ymm[2 * i], c.ymm[2 * i + 1]) = (one, one, one, if i == r { q1 } else { one });
                }
            });
            assert_eq!((c.ymm[3], jit.stats.left_for_interpreter), (q1, left));
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn what_is_not_a_number_is_made_a_single_or_a_double_without_leaving() {
        // (R305.) cvtsd2ss, cvtpd2ps, cvtss2sd, cvtps2pd xmm1, xmm2, each before a
        // syscall: the sign is kept, the quiet bit set, and of what it carries the
        // upper bits; a signalling one says an invalid operation, a quiet one nothing.
        let loud = |c: &Cpu| c.mxcsr & 1;
        // A double and the single of it; then a single and the double of it.
        for (narrows, double, single, invalid) in [
            (true, 0x7ff8_0000_0000_0000u64, 0x7fc0_0000u32, 0),
            (true, 0xfff8_0000_2000_0000, 0xffc0_0001, 0),
            (true, 0x7ff0_0000_2000_0000, 0x7fc0_0001, 1),
            (true, 0xfff4_0000_4000_0000, 0xffe0_0002, 1),
            (true, 0x7ff0_0000_0000_0001, 0x7fc0_0000, 1),
            (true, 0x7fff_ffff_ffff_ffff, 0x7fff_ffff, 0),
            (false, 0x7ff8_0000_0000_0000, 0x7fc0_0000, 0),
            (false, 0xfff8_0000_2000_0000, 0xffc0_0001, 0),
            (false, 0x7ff8_0000_2000_0000, 0x7f80_0001, 1),
            (false, 0xfffc_0000_4000_0000, 0xffa0_0002, 1),
            (false, 0x7fff_ffff_e000_0000, 0x7fff_ffff, 0),
        ] {
            for pre in if narrows { [Some(0xf2u8), Some(0x66)] } else { [Some(0xf3), None] } {
                let code: Vec<u8> = pre.into_iter().chain([0x0f, 0x5a, 0xca, 0x0f, 0x05]).collect();
                let mut m = guest(&code, &[]);
                let mut jit = Jit::new(true, 1).unwrap();
                let c = both(&mut jit, &mut m, CODE, &|c| {
                    (c.xmm[2], c.xmm[3]) = (0x1111_2222_3333_4444, 7);
                    (c.xmm[4], c.xmm[5]) = match pre {
                        Some(0xf2) => (double, 9),
                        Some(0x66) => (double, 1.5f64.to_bits()),
                        Some(0xf3) => (single as u64 | 5 << 32, 9),
                        _ => (single as u64 | (2.5f32.to_bits() as u64) << 32, 9),
                    };
                });
                let want = match pre {
                    Some(0xf2) => (0x1111_2222_0000_0000 | single as u64, 7),
                    Some(0x66) => (single as u64 | (1.5f32.to_bits() as u64) << 32, 0),
                    Some(0xf3) => (double, 7),
                    _ => (double, 2.5f64.to_bits()),
                };
                assert_eq!((c.xmm[2], c.xmm[3], loud(&c)), (want.0, want.1, invalid), "{pre:02x?} of {double:#x}");
                assert_eq!((jit.stats.entered, jit.stats.checked, jit.stats.in_blocks, jit.stats.left_for_interpreter), (1, 1, 1, 0));
            }
        }
    }

    #[test]
    fn what_is_not_a_number_in_a_packed_result_is_made_as_x86_makes_it_without_leaving() {
        // (R303.) ADD, SUB, MUL, DIV and SQRT of every element, of doubles and of
        // singles, legacy and behind VEX at 128 bits and at 256, of registers every
        // way they can be one, of the upper eight, and from memory; every two of
        // twelve values in one element, and others beside them in the rest, so that
        // each element is mended by itself. Held to the interpreter, MXCSR too, and
        // no block is left for it.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let doubles: [u64; 12] = [
            0, 1 << 63, 1.5f64.to_bits(), (-3.0f64).to_bits(), f64::INFINITY.to_bits(), f64::NEG_INFINITY.to_bits(), 1, 0x7fef_ffff_ffff_ffff,
            0x7ff8_0000_0000_0011, 0xfff8_0000_0000_0012, 0x7ff0_0000_0000_0013, 0xfff4_0000_0000_0014,
        ];
        let singles: [u32; 12] = [
            0, 1 << 31, 1.5f32.to_bits(), (-3.0f32).to_bits(), f32::INFINITY.to_bits(), f32::NEG_INFINITY.to_bits(), 1, 0x7f7f_ffff, 0x7fc0_0011, 0xffc0_0012, 0x7f80_0013,
            0xffa0_0014,
        ];
        for double in [true, false] {
            let pp = double as u8;
            let mut code = Vec::new();
            let mut programs = Vec::new();
            for op in [0x58u8, 0x59, 0x5c, 0x5e, 0x51] {
                // op xmm1, xmm2; xmm1, xmm1; xmm1, [rsi]; xmm9, xmm10.
                let legacy: [&[u8]; 4] = [&[0x0f, op, 0xca], &[0x0f, op, 0xc9], &[0x0f, op, 0x0e], &[0x45, 0x0f, op, 0xca]];
                for one in legacy {
                    programs.push(CODE + code.len() as u64);
                    if double {
                        code.push(0x66);
                    }
                    code.extend(one);
                    code.extend([0x0f, 0x05]);
                }
                for long in [false, true] {
                    for (reg, v, rm) in [(3, 1, Ok(2)), (1, 1, Ok(2)), (2, 1, Ok(2)), (1, 1, Ok(1)), (3, 1, Err(0)), (1, 1, Err(0)), (11, 9, Ok(10))] {
                        programs.push(CODE + code.len() as u64);
                        // (A root has no first operand.)
                        code.extend(vex3(1, pp, long, op, reg, if op == 0x51 { 0 } else { v }, rm));
                        // What was made goes on into another: vmulpX ymm15, ymm<reg>, ymm14.
                        code.extend(vex3(1, pp, true, 0x59, 15, reg, Ok(14)));
                        code.extend([0x0f, 0x05]);
                    }
                }
            }
            let mut m = guest(&code, &[0; 64]);
            for check in [true, false] {
                let mut jit = Jit::new(check, 1).unwrap();
                // (In a run they are looked at together, R301.)
                jit.given_up = no_runs(&code);
                for a in 0..12 {
                    for b in 0..12 {
                        // Element `e` of an operand whose first is `i`: the values in
                        // turn, so that every element has two of its own.
                        let of = |i: usize, e: usize| match double {
                            true => doubles[(i + 5 * e) % 12],
                            false => (singles[(i + 5 * e) % 12] as u64) | (singles[(i + 5 * e + 7) % 12] as u64) << 32,
                        };
                        let second: Vec<u8> = (0..4).flat_map(|e| of(b, e).to_le_bytes()).collect();
                        m.write_bytes(DATA, &second).unwrap();
                        for &rip in &programs {
                            both(&mut jit, &mut m, rip, &|c| {
                                for r in 0..16 {
                                    let i = if r == 2 || r == 10 { b } else { a };
                                    (c.xmm[2 * r], c.xmm[2 * r + 1], c.ymm[2 * r], c.ymm[2 * r + 1]) = (of(i, 0), of(i, 1), of(i, 2), of(i, 3));
                                }
                                let two = if double { 2.0f64.to_bits() } else { 2.0f32.to_bits() as u64 * 0x1_0000_0001 };
                                (c.xmm[28], c.xmm[29], c.ymm[28], c.ymm[29]) = (two, two, two, two);
                                c.reg[RSI] = DATA;
                            });
                        }
                    }
                }
                assert!(jit.stats.entered as usize >= programs.len() * 144);
                assert_eq!(jit.stats.left_for_interpreter, 0);
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    /// `op xmm<reg>, [rsi + disp]` (a legacy scalar instruction of `pre`).
    fn scalar_of_memory(pre: u8, op: u8, reg: u8, disp: u8) -> Vec<u8> {
        vec![pre, 0x0f, op, 0x46 | reg << 3, disp]
    }

    /// Every address of `code` at `CODE`: a set by which no run is made of it (R301).
    fn no_runs(code: &[u8]) -> translate::Refused {
        (CODE..CODE + code.len() as u64).collect()
    }

    /// How many checks for what is not a number a block has, with no runs (R301).
    fn checks_in(code: &[u8], exact: bool) -> usize {
        let b = translate::translate_with(&guest(code, &[]), CODE, exact, false, &Default::default(), &no_runs(code), &mut Default::default()).unwrap();
        b.words.iter().filter(|&&w| w & 0xff00_001f == a64::b_cond(a64::Cond::Vs, 0)).count()
    }

    #[test]
    fn a_chain_of_scalar_operations_is_the_interpreters_whatever_the_operands() {
        // (R295.) movsd xmm1, [rsi]; op xmm1, [rsi + 8]; op xmm1, xmm2;
        // op xmm1, [rsi + 16], of every three operations, of doubles and of
        // singles; and with a root of itself in each place. What is not a number is
        // made in each place and by each operand.
        let d = |x: f64| x.to_bits();
        let f = |x: f32| x.to_bits() as u64 | 0xabcd_ef01 << 32;
        let doubles = [d(1.5), d(0.0), d(-3.0), d(f64::INFINITY), d(f64::NEG_INFINITY), 0x7ff8_0000_0000_0001, 0xfff0_0000_0000_0002];
        let singles = [f(1.5), f(0.0), f(-3.0), f(f32::INFINITY), f(f32::NEG_INFINITY), 0x7fc0_0001 | 5 << 32, 0xff80_0002 | 5 << 32];
        for (pre, values) in [(0xf2u8, doubles), (0xf3, singles)] {
            let mut list = Vec::new();
            for a in [0x58u8, 0x59, 0x5c, 0x5e, 0x51] {
                for b in [0x58u8, 0x59, 0x5c, 0x5e, 0x51] {
                    for c in [0x58u8, 0x59, 0x5c, 0x5e, 0x51] {
                        let of = |op: u8, else_: Vec<u8>| if op == 0x51 { vec![pre, 0x0f, 0x51, 0xc9] } else { else_ };
                        let code = [
                            scalar_of_memory(pre, 0x10, 1, 0),
                            of(a, scalar_of_memory(pre, a, 1, 8)),
                            of(b, vec![pre, 0x0f, b, 0xca]),
                            of(c, scalar_of_memory(pre, c, 1, 16)),
                        ]
                        .concat();
                        assert_eq!(checks_in(&code, false), 1, "{code:02x?}");
                        list.push((code, 4));
                    }
                }
            }
            let n = values.len();
            let value = |case: usize, i: u32| values[case / n.pow(i) % n];
            let checked = sse(&list, n.pow(4), &|case| [value(case, 0), value(case, 1), value(case, 2)].iter().flat_map(|v| v.to_le_bytes()).collect(), &|case, c| {
                fill_xmm(c);
                c.xmm[4] = value(case, 3);
                c.reg[RSI] = DATA;
            });
            assert!(checked > 0);
        }
    }

    #[test]
    fn what_is_a_chain_and_what_ends_one() {
        // (R295.) Each program, how many checks it has, and that it does what the
        // interpreter does, from numbers and from what is not one, ordered and not.
        let load = |reg: u8, disp: u8| scalar_of_memory(0xf2, 0x10, reg, disp);
        let mul = |reg: u8, disp: u8| scalar_of_memory(0xf2, 0x59, reg, disp);
        let add = |reg: u8, disp: u8| scalar_of_memory(0xf2, 0x58, reg, disp);
        let store = || scalar_of_memory(0xf2, 0x11, 1, 0x40);
        let by_rdi = || vec![0xf2, 0x0f, 0x59, 0x4f, 0x08]; // mulsd xmm1, [rdi + 8]
        let by_index = || vec![0xf2, 0x0f, 0x59, 0x0c, 0x3e]; // mulsd xmm1, [rsi + rdi]
        let add_rdi = || vec![0x48, 0x83, 0xc7, 0x08]; // add rdi, 8
        let sub_rbx = || vec![0x48, 0x29, 0xd3]; // sub rbx, rdx
        let add_rbx = || vec![0x48, 0x03, 0xda]; // add rbx, rdx
        let lea_rdx = || vec![0x48, 0x8d, 0x54, 0x1f, 0x05]; // lea rdx, [rdi + rbx + 5]
        let lea_stack = || vec![0x48, 0x8d, 0x54, 0x24, 0x08]; // lea rdx, [rsp + 8]
        let v = |op: u8, reg: u8, first: u8, rm: Result<u8, u8>| vex3(1, 3, false, op, reg, first, rm);
        // (VMOVSD from memory has no first source.)
        let vload = |disp: u8| v(0x10, 1, 0, Err(disp));
        let programs: Vec<(Vec<Vec<u8>>, usize, &str)> = vec![
            (vec![load(1, 0), mul(1, 8), add(1, 16), store()], 1, "the plain one"),
            (vec![load(1, 0), mul(1, 8), store()], 1, "one operation is as it was"),
            (vec![mul(1, 8), add(1, 16)], 2, "no load before"),
            (vec![load(1, 0), add_rdi(), mul(1, 8), sub_rbx(), lea_rdx(), add(1, 16), store(), add_rbx()], 1, "additions between"),
            (vec![load(1, 0), mul(1, 8), add_rdi(), add(1, 16), add_rdi(), by_rdi(), store()], 2, "an address made of what was put off"),
            (vec![load(1, 0), mul(1, 8), add_rdi(), add(1, 16), add_rdi(), by_index(), store()], 2, "and an index"),
            (vec![load(1, 0), add_rdi(), by_rdi(), add(1, 16)], 2, "put off before the first operation"),
            (vec![load(1, 0), mul(1, 8), by_rdi(), add_rdi(), add(1, 16)], 1, "written after it was read"),
            (vec![load(1, 0), mul(1, 8), load(2, 0), add(1, 16), mul(1, 24)], 3, "another register's load"),
            (vec![load(1, 0), mul(1, 8), mul(2, 8), add(1, 16)], 3, "another register's operation"),
            (vec![load(1, 0), mul(1, 8), add(1, 16), load(1, 24), mul(1, 8), add(1, 0)], 2, "two, one after the other"),
            (vec![load(1, 0), mul(1, 8), store(), add(1, 16), mul(1, 24)], 3, "a store between"),
            (vec![load(1, 0), mul(1, 8), scalar_of_memory(0xf2, 0x5d, 1, 16), add(1, 24)], 2, "MINSD, which forgets (and has no check since R304)"),
            (vec![load(1, 0), mul(1, 8), vec![0xf2, 0x0f, 0x51, 0xca], add(1, 24)], 3, "another's root"),
            (vec![load(1, 0), mul(1, 8), scalar_of_memory(0xf2, 0x51, 1, 16), add(1, 24)], 3, "memory's root"),
            (vec![load(1, 0), mul(1, 8), vec![0xf2, 0x0f, 0x51, 0xc9], vec![0xf2, 0x0f, 0x59, 0xc9]], 1, "its own root and its square"),
            (vec![load(1, 0), scalar_of_memory(0xf3, 0x58, 1, 8), scalar_of_memory(0xf3, 0x58, 1, 16)], 2, "of the other precision"),
            (vec![vec![0xf2, 0x0f, 0x10, 0xca], mul(1, 8), add(1, 16)], 2, "a register's load, which keeps the upper half"),
            (vec![vec![0x0f, 0x10, 0x0e], mul(1, 8), add(1, 16)], 2, "a load of all 128 bits"),
            (vec![vec![0x0f, 0x10, 0x0e], vec![0x0f, 0x58, 0x4e, 0x10], vec![0x0f, 0x59, 0x4e, 0x20]], 2, "the packed"),
            (vec![load(1, 0), mul(1, 8), lea_stack(), add(1, 16)], 1, "an address of the stack's"),
            (vec![vload(0), v(0x59, 1, 1, Err(8)), v(0x58, 1, 1, Ok(2)), v(0x5c, 1, 1, Err(16))], 1, "behind VEX"),
            (vec![vload(0), v(0x59, 1, 1, Err(8)), v(0x58, 1, 2, Ok(1)), v(0x5c, 1, 1, Err(16))], 3, "the first source another"),
            (vec![vload(0), v(0x59, 1, 1, Err(8)), v(0x58, 2, 1, Err(8)), v(0x5c, 1, 1, Err(16))], 3, "into another"),
            (vec![load(1, 0), v(0x59, 1, 1, Err(8)), v(0x58, 1, 1, Err(8))], 2, "VEX after one that is not"),
            (vec![vload(0), mul(1, 8), add(1, 16)], 2, "and the other way about"),
            (vec![load(1, 0), mul(1, 8), vec![0x48, 0x83, 0xd7, 0x00], add(1, 16)], 2, "ADC, which reads the flags"),
            (vec![load(1, 0), mul(1, 8), vec![0x48, 0x03, 0x3e], add(1, 16)], 2, "an addition from memory"),
            (vec![load(1, 0), mul(1, 8), vec![0x66, 0x83, 0xc7, 0x01], add(1, 16)], 2, "an addition of 16 bits"),
        ];
        let nan = 0x7ff8_0000_0000_0007u64;
        for (parts, checks, what) in &programs {
            let n = parts.len();
            // With the flags read at the end, so that what is put off has to leave
            // them: adc ecx, 0; setz al.
            let code = [parts.concat(), vec![0x83, 0xd1, 0x00, 0x0f, 0x05]].concat();
            let b = translate(&guest(&code, &[]), CODE, false).unwrap();
            assert!(b.starts.len() >= n, "{what}: {} in the block", b.starts.len());
            for ordered in [false, true] {
                assert_eq!(checks_in(&parts.concat(), ordered), *checks, "{what}, ordered {ordered}");
            }
            for bad in 0..6usize {
                let data: Vec<u8> = (0..16).flat_map(|i| if i + 1 == bad { nan } else { (i as f64 + 1.5).to_bits() }.to_le_bytes()).collect();
                for (check, ordered) in [(true, false), (false, false), (false, true)] {
                    let mut m = guest(&code, &data);
                    let mut jit = Jit::new(check, 1).unwrap();
                    jit.ordered = ordered;
                    for flags in [0u64, 0x8d5] {
                        both(&mut jit, &mut m, CODE, &|c| {
                            fill_xmm(c);
                            c.ymm[2] = 77;
                            c.ymm[3] = 78;
                            (c.xmm[4], c.xmm[5]) = (if bad == 5 { nan } else { 2.5f64.to_bits() }, 9);
                            (c.reg[RSI], c.reg[crate::cpu::RDI], c.reg[RBX], c.reg[RDX]) = (DATA, if what.contains("index") { 8 } else { DATA + 8 }, 40, 3);
                            c.rflags |= flags;
                        });
                    }
                }
            }
        }
    }

    #[test]
    fn a_chain_with_the_flags_read_after_it_and_at_a_blocks_end() {
        // (R295.) k NOPs; cmp rbx, rdx; movsd xmm1, [rsi]; mulsd xmm1, [rsi + 8];
        // [add rdi, 8;] addsd xmm1, [rsi + 16]; jcc over; mov ecx, 5; over: sbb
        // rdi, 0; syscall. The jump asks the comparison, or the addition that was
        // put off; and the block's 64 instructions end at every place in it.
        for between in [false, true] {
            for cc in 0..16u8 {
                for k in if cc < 2 { 48..66 } else { 0..1 } {
                    let mut code = vec![0x90; k];
                    code.extend([0x48, 0x39, 0xd3]);
                    code.extend(scalar_of_memory(0xf2, 0x10, 1, 0));
                    code.extend(scalar_of_memory(0xf2, 0x59, 1, 8));
                    if between {
                        code.extend([0x48, 0x83, 0xc7, 0x08]);
                    }
                    code.extend(scalar_of_memory(0xf2, 0x58, 1, 16));
                    code.extend([0x70 | cc, 5, 0xb9, 5, 0, 0, 0, 0x48, 0x83, 0xdf, 0x00, 0x0f, 0x05]);
                    for nan in [false, true] {
                        let data: Vec<u8> = [1.5f64, if nan { f64::NAN } else { 2.0 }, 3.0].iter().flat_map(|v| v.to_le_bytes()).collect();
                        for (rbx, rdx, rdi) in [(1, 2, 5), (2, 1, u64::MAX - 7), (3, 3, i64::MAX as u64), (1 << 63, 1, u64::MAX)] {
                            for check in [true, false] {
                                let mut m = guest(&code, &data);
                                let mut jit = Jit::new(check, 1).unwrap();
                                both(&mut jit, &mut m, CODE, &|c| {
                                    (c.reg[RSI], c.reg[crate::cpu::RDI], c.reg[RBX], c.reg[RDX]) = (DATA, rdi, rbx, rdx);
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_fault_in_a_chain_is_at_its_own_load_with_all_before_it_done() {
        // (R295.) add edx, 1; movsd xmm1, [rsi]; mulsd xmm1, [rdi]; add rdx, 8;
        // addsd xmm1, [rbx]; sub rdx, 1; divsd xmm1, [rsp + 8]; syscall, with each
        // of the four in turn where nothing is mapped, and outside the memory.
        let code = [
            0x83u8, 0xc2, 0x01, 0xf2, 0x0f, 0x10, 0x0e, 0xf2, 0x0f, 0x59, 0x0f, 0x48, 0x83, 0xc2, 0x08, 0xf2, 0x0f, 0x58, 0x0b, 0x48, 0x83, 0xea, 0x01, 0xf2, 0x0f, 0x5e, 0x4c, 0x24,
            0x08, 0x0f, 0x05,
        ];
        assert_eq!(checks_in(&code, false), 1);
        let data: Vec<u8> = [1.5f64, 2.5, 3.5, 0.0, 4.5].iter().flat_map(|v| v.to_le_bytes()).collect();
        for (which, reg) in [RSI, crate::cpu::RDI, RBX, crate::cpu::RSP].into_iter().enumerate() {
            for bad in [0x90_0000u64, 1 << 60] {
                for ordered in [false, true] {
                    let mut m = guest(&code, &data);
                    let begin = || {
                        let mut c = Cpu::new(CODE, DATA + 24);
                        fill_xmm(&mut c);
                        (c.reg[RSI], c.reg[crate::cpu::RDI], c.reg[RBX], c.reg[RDX]) = (DATA, DATA + 8, DATA + 16, 100);
                        c.reg[reg] = bad;
                        c
                    };
                    let mut alone = begin();
                    let want = loop {
                        match cpu::step(&mut alone, &mut m) {
                            Ok(_) => {}
                            Err(stop) => break stop,
                        }
                    };
                    let mut jit = Jit::new(false, 1).unwrap();
                    jit.ordered = ordered;
                    let mut c = begin();
                    let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                    assert_eq!(stop, want, "load {which} at {bad:#x}");
                    assert_eq!(c.rip, CODE + [3, 7, 15, 23][which]);
                    // (Flags that are written over later in the block are not kept
                    // for a fault, chain or none.)
                    c.rflags = alone.rflags;
                    if let Some(what) = differs(&alone, &c, &[], &m) {
                        panic!("load {which} at {bad:#x}, ordered {ordered}: {what}");
                    }
                    // (With RSP outside the memory no block is begun at all.)
                    assert!(jit.stats.entered >= 1 || (which, bad) == (3, 1 << 60));
                }
            }
        }
    }

    #[test]
    fn a_chain_the_host_refuses_for_its_alignment_is_one_no_more() {
        // (R295.) mov ecx, 5; again: movsd xmm1, [rsi]; mulsd xmm1, [rdi]; addsd
        // xmm1, [rbx]; addsd xmm2, xmm1; sub ecx, 1; jne again; syscall, ordered,
        // with each load in turn across a line of 16 bytes. The refusal is said of
        // the chain's first; the next is of the load itself; and then there are no
        // more.
        let code = [
            0xb9, 5, 0, 0, 0, 0xf2, 0x0f, 0x10, 0x0e, 0xf2, 0x0f, 0x59, 0x0f, 0xf2, 0x0f, 0x58, 0x0b, 0xf2, 0x0f, 0x58, 0xd1, 0x83, 0xe9, 0x01, 0x75, 0xeb, 0x0f, 0x05,
        ];
        let mut data = vec![0u8; 256];
        for (i, v) in [(0usize, 1.5f64), (16, 2.5), (32, 3.5), (64 + 13, 4.5)] {
            data[i..i + 8].copy_from_slice(&v.to_le_bytes());
        }
        for (which, reg) in [RSI, crate::cpu::RDI, RBX].into_iter().enumerate() {
            let mut m = guest(&code, &data);
            let mut jit = Jit::new(false, 1).unwrap();
            jit.ordered = true;
            let mut refused = Vec::new();
            for _ in 0..4 {
                both(&mut jit, &mut m, CODE, &|c| {
                    (c.reg[RSI], c.reg[crate::cpu::RDI], c.reg[RBX]) = (DATA, DATA + 16, DATA + 32);
                    c.reg[reg] = DATA + 64 + 13;
                    c.xmm[4] = 1.0f64.to_bits();
                });
                refused.push(jit.stats.faults);
            }
            let most = if which == 0 { 1 } else { 2 };
            assert_eq!(jit.stats.refused, most, "load {which}");
            assert!(refused[1] == refused[3], "load {which} is refused again and again: {refused:?}");
            // Named itself, the others of the chain are checked one by one too.
            let one: translate::Refused = [CODE + [5, 9, 13][which]].into_iter().collect();
            let count = |refused: &translate::Refused, ordered: bool| {
                let b = translate::translate_with(&m, CODE, false, ordered, refused, &Default::default(), &mut Default::default()).unwrap();
                b.words.iter().filter(|&&w| w & 0xff00_001f == a64::b_cond(a64::Cond::Vs, 0)).count()
            };
            assert_eq!((count(&Default::default(), true), count(&one, true), count(&one, false)), (2, 3, 2));
        }
    }

    /// Numbers that only look like chance, the same every time.
    struct Dice(u64);
    impl Dice {
        fn roll(&mut self, sides: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 20) % sides as u64) as usize
        }
    }

    /// A program for a run (R301): `n` instructions drawn from what may stand in one,
    /// of doubles for the most part or of singles, at 128 bits and 256, legacy ones
    /// between, every register written by some; and SYSCALL. One load, the `far`th
    /// vector operand in memory, goes by R10, and the rest by RSI or RDI. Every other
    /// program is as a matrix product's: what is summed up in twelve registers, and
    /// the other four for what is multiplied, so that a run goes on and the upper
    /// halves are more than there is room for.
    fn run_program(dice: &mut Dice, n: usize, double: bool, far: usize, legacy: bool) -> Vec<u8> {
        let mut code = Vec::new();
        let mut loads = 0;
        let product = dice.roll(2) == 0;
        // An operand in memory at a multiple of 32, or a register.
        let mut operand = |dice: &mut Dice, often: usize| -> (u8, u8, Vec<u8>) {
            if dice.roll(often) != 0 {
                let r = dice.roll(16) as u8;
                return (r >> 3, 0xc0 | r & 7, vec![]);
            }
            loads += 1;
            match (loads - 1 == far, dice.roll(2)) {
                (true, _) => (1, 0x02, vec![]),
                (_, 0) => (0, 0x46, vec![32 * dice.roll(4) as u8]),
                _ => (0, 0x47, vec![32 * dice.roll(4) as u8]),
            }
        };
        let vex = |map: u8, pp: u8, w: bool, long: bool, op: u8, reg: u8, v: u8, (b, modrm, disp): (u8, u8, Vec<u8>)| {
            let mut c = vec![0xc4, (!reg >> 3 & 1) << 7 | 0x40 | (!b & 1) << 5 | map, (w as u8) << 7 | (!v & 15) << 3 | (long as u8) << 2 | pp, op, modrm | (reg & 7) << 3];
            c.extend(disp);
            c
        };
        let old = |pre: u8, op: &[u8], reg: u8, (b, modrm, disp): (u8, u8, Vec<u8>)| {
            let mut c = if pre == 0 { vec![] } else { vec![pre] };
            c.push(0x40 | (reg >> 3) << 2 | b);
            c.push(0x0f);
            c.extend(op);
            c.push(modrm | (reg & 7) << 3);
            c.extend(disp);
            c
        };
        for _ in 0..n {
            let (mut reg, mut v, mut long) = (dice.roll(16) as u8, dice.roll(16) as u8, dice.roll(4) != 0);
            let double = double != (dice.roll(if product { 200 } else { 24 }) == 0);
            let pp = double as u8;
            let old_one = legacy && dice.roll(3) == 0;
            if product {
                (v, long) = (dice.roll(4) as u8, long || dice.roll(8) != 0);
                if dice.roll(4) != 0 {
                    reg = 4 + dice.roll(12) as u8;
                    code.extend(match old_one {
                        true => old(if double { 0x66 } else { 0 }, &[0x58], reg, operand(dice, 4)),
                        false => vex(2, 1, double, long, [0xb8u8, 0xb6, 0xbc, 0xba][dice.roll(4)], reg, v, operand(dice, 4)),
                    });
                    continue;
                }
                reg = dice.roll(4) as u8;
            }
            code.extend(match if product { 13 + dice.roll(7) } else { dice.roll(20) } {
                // The FMAs, all twenty-four of them; the sums more often than the rest.
                0..8 if !old_one => {
                    let op = [0x98u8, 0x96, 0x97, 0x9a, 0x9c, 0x9e, 0x98, 0x98][dice.roll(8)] + 0x10 * dice.roll(3) as u8;
                    vex(2, 1, double, long, op, reg, v, operand(dice, 4))
                }
                0..12 => {
                    let op = [0x58u8, 0x59, 0x5c, 0x58, 0x59, 0x5e, 0x51, 0x58][dice.roll(8)];
                    match old_one {
                        true => old(if double { 0x66 } else { 0 }, &[op], reg, operand(dice, 4)),
                        false => vex(1, pp, false, long, op, reg, if op == 0x51 { 0 } else { v }, operand(dice, 4)),
                    }
                }
                // ADDSUB, and the sums of neighbours.
                12 => {
                    let (op, pre) = ([0xd0u8, 0x7c][dice.roll(2)], if double { 1 } else { 3 });
                    match old_one {
                        true => old([0, 0x66, 0, 0xf2][pre as usize], &[op], reg, operand(dice, 4)),
                        false => vex(1, pre, false, false, op, reg, v, operand(dice, 4)),
                    }
                }
                // Loads and copies, and one element everywhere.
                13 | 14 => match (old_one, dice.roll(3)) {
                    (true, _) => old(0x66, &[0x28], reg, operand(dice, 2)),
                    (_, 0) => vex(2, 1, false, true, if double { 0x19 } else { 0x18 }, reg, 0, operand(dice, 2)),
                    _ => vex(1, pp, false, long, 0x10, reg, 0, operand(dice, 2)),
                },
                // Orders of elements, and the logic of them.
                15 => match dice.roll(5) {
                    0 => [vex(3, 1, double, true, if double { 0x01 } else { 0x04 }, reg, 0, operand(dice, 4)), vec![0x4e]].concat(),
                    1 => [vex(3, 1, false, true, 0x06, reg, v, operand(dice, 4)), vec![0x21]].concat(),
                    2 => [vex(1, pp, false, long, 0xc6, reg, v, operand(dice, 4)), vec![5]].concat(),
                    3 if legacy => [old(0x66, &[0x70], reg, operand(dice, 4)), vec![0x4e]].concat(),
                    _ => vex(1, pp, false, long, [0x14, 0x15, 0x57, 0x54][dice.roll(4)], reg, v, operand(dice, 4)),
                },
                // The general registers: add rdi, 32; sub rdi, 32; add rdi, 0x20 by
                // LEA; add rcx, rdx; test rdx, rdx; cmp eax, 7; mov r9d, 5; mov r8,
                // rcx; cmovne rbx, rcx; cmovbe ebx, edx.
                16..19 => match dice.roll(10) {
                    0 => vec![0x48, 0x83, 0xc7, 0x20],
                    1 => vec![0x48, 0x83, 0xef, 0x20],
                    2 => vec![0x48, 0x8d, 0x7f, 0x20],
                    3 => vec![0x48, 0x01, 0xd1],
                    4 => vec![0x48, 0x85, 0xd2],
                    5 => vec![0x83, 0xf8, 0x07],
                    6 => vec![0x41, 0xb9, 5, 0, 0, 0],
                    7 => vec![0x49, 0x89, 0xc8],
                    8 => vec![0x48, 0x0f, 0x45, 0xd9],
                    _ => vec![0x0f, 0x46, 0xda],
                },
                _ => vec![0x0f, 0x18, 0x4e, 0x40],
            });
        }
        code.extend([0x0f, 0x05]);
        code
    }

    const FAR: u64 = DATA + 0x2_0000;

    /// The registers such a program begins with: numbers of its precision, a little
    /// over one, and where its operands are.
    fn run_begins(c: &mut Cpu, double: bool) {
        for i in 0..32 {
            c.xmm[i] = run_number(i, double);
            c.ymm[i] = run_number(i + 32, double);
        }
        (c.reg[RSI], c.reg[crate::cpu::RDI], c.reg[10]) = (DATA, DATA + 2048, FAR);
        (c.reg[2], c.reg[crate::cpu::RCX], c.reg[crate::cpu::RAX]) = (3, 5, 7);
        // (The flags as something left them: overflow, sign, carry.)
        c.rflags |= 0x881;
    }

    fn run_number(i: usize, double: bool) -> u64 {
        let x = 1.0 + (i * 37 % 64) as f64 / 256.0;
        if double { x.to_bits() } else { (x as f32).to_bits() as u64 * 0x1_0000_0001 }
    }

    #[test]
    fn a_run_of_packed_operations_is_the_interpreters_whatever_is_in_it() {
        // (R301.) Programs drawn from all that may stand in a run, each of some tens
        // of instructions: with numbers alone; and then, each time with nothing
        // known of it, with something else in one element of a register or of
        // memory: not a number, quiet or signalling, infinity, nothing. Held to the
        // interpreter at the end, MXCSR and the count too.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let mut dice = Dice(0x1234_5678_9abc_def1);
        let (mut runs, mut kept, mut given_up) = (0, 0, 0);
        for which in 0..240 {
            let (double, legacy, loose, ordered) = (which % 3 != 0, which % 4 == 0, which % 5 < 3, which % 7 == 0);
            let n = 6 + dice.roll(70);
            let code = run_program(&mut dice, n, double, usize::MAX, legacy);
            let one = |exact: bool, bad: Option<(usize, u64)>| {
                let mut data: Vec<u64> = (0..512).map(|i| run_number(i, double)).collect();
                if let Some((at, what)) = bad.filter(|b| b.0 >= 64) {
                    // (At both places the operands are at.)
                    for at in [at - 64, at - 64 + 256] {
                        data[at % 512] = what;
                    }
                }
                let mut m = guest(&code, &data.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>());
                let mut jit = Jit::new(exact, 1).unwrap();
                jit.ordered = ordered;
                let mut before = 0;
                for _ in 0..if bad.is_some() { 5 } else { 2 } {
                    before = jit.stats.given_up;
                    both(&mut jit, &mut m, CODE, &|c| {
                        run_begins(c, double);
                        if let Some((at, what)) = bad.filter(|b| b.0 < 64) {
                            if at < 32 { c.xmm[at] = what } else { c.ymm[at - 32] = what }
                        }
                    });
                }
                // What is given up is not begun again.
                assert_eq!(jit.stats.given_up, before, "{code:02x?}");
                before
            };
            let mut all = || {
                let many = translate(&guest(&code, &[]), CODE, false).unwrap().runs.len();
                runs += many;
                kept += (many > 0 && one(false, None) == 0) as usize;
                one(true, None);
                let bads: [u64; 6] = match double {
                    true => [0x7ff8_0000_0000_0011, 0xfff8_0000_0000_0012, 0x7ff0_0000_0000_0013, f64::INFINITY.to_bits(), f64::NEG_INFINITY.to_bits(), 0],
                    false => [0x3f80_0000_7fc0_0011, 0xffc0_0012_3f80_0000, 0x3f80_0000_7f80_0013, 0x7f80_0000_3f80_0000, 0xff80_0000, 0],
                };
                for bad in bads {
                    given_up += one(false, Some((dice.roll(64 + 32), bad)));
                }
                one(true, Some((dice.roll(64 + 32), bads[0])));
            };
            if loose { with_loose(&mut all) } else { all() }
        }
        assert!(runs > 150 && kept > 120 && given_up > 250, "{runs} runs, {kept} programs whose runs were kept, {given_up} given up");
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn a_run_that_the_host_faults_in_is_begun_again_as_it_began() {
        // (R301.) The same programs with one operand in memory where nothing is: the
        // fault is of that instruction, with everything before it done and nothing
        // after. And where something is, it goes on.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let mut dice = Dice(0xfeed_beef_1234_5671);
        let (mut given_up, mut beside, mut refused) = (0, 0, 0);
        for which in 0..400 {
            let (double, legacy, loose, ordered) = (which % 3 != 0, which % 4 == 0, which % 5 < 3, which % 7 == 0);
            let n = 6 + dice.roll(56);
            let far = dice.roll(8);
            let code = run_program(&mut dice, n, double, far, legacy);
            let data: Vec<u8> = (0..512).flat_map(|i| run_number(i, double).to_le_bytes()).collect();
            let mut one = || {
                let mut alone = Cpu::new(CODE, DATA + 4096);
                run_begins(&mut alone, double);
                let mut m = guest(&code, &data);
                let want = loop {
                    match cpu::step(&mut alone, &mut m) {
                        Ok(Step::Syscall) => return,
                        Ok(Step::Next) => {}
                        Err(stop) => break stop,
                    }
                };
                // Flags that are written over before anything reads them have no record
                // in a block, and a fault between finds older ones, run or no run: they
                // are to be x86's, or what a block without runs leaves.
                let mut plain = 0;
                for (exact, with_runs) in [(false, false), (false, true), (true, true)] {
                    let mut c = Cpu::new(CODE, DATA + 4096);
                    run_begins(&mut c, double);
                    let mut jit = Jit::new(exact, 1).unwrap();
                    if !with_runs {
                        jit.given_up = no_runs(&code);
                    }
                    jit.ordered = ordered;
                    let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                    cpu::settle(&mut c);
                    assert_eq!(stop, want, "{code:02x?}");
                    if !with_runs {
                        plain = c.rflags;
                    } else {
                        assert!(c.rflags == alone.rflags || c.rflags == plain, "{which}: {:#x} for {:#x}", c.rflags, alone.rflags);
                    }
                    c.rflags = alone.rflags;
                    assert_eq!(differs(&alone, &c, &[], &m), None, "{which}: {code:02x?}");
                    given_up += jit.stats.given_up;
                }
                m.map(FAR, 4096, R | W).unwrap();
                m.write_bytes(FAR, &data[..256]).unwrap();
                both(&mut Jit::new(false, 1).unwrap(), &mut m, CODE, &|c| run_begins(c, double));
                // Beside a multiple of 16: a legacy operand there is a fault that
                // the block looks for; and where memory is ordered the host refuses
                // an element that lies across one (R271).
                let begins = |c: &mut Cpu| {
                    run_begins(c, double);
                    c.reg[10] += 13;
                };
                if legacy && !loose {
                    let (mut alone, mut c) = (Cpu::new(CODE, DATA + 4096), Cpu::new(CODE, DATA + 4096));
                    begins(&mut alone);
                    begins(&mut c);
                    let want = loop {
                        match cpu::step(&mut alone, &mut m) {
                            Ok(Step::Syscall) => break None,
                            Ok(Step::Next) => {}
                            Err(stop) => break Some(stop),
                        }
                    };
                    let mut jit = Jit::new(false, 1).unwrap();
                    let got = match jit.run(&mut c, &mut m) {
                        Event::Stop(stop) => Some(stop),
                        _ => None,
                    };
                    cpu::settle(&mut c);
                    c.rflags = alone.rflags;
                    assert_eq!(got, want);
                    assert_eq!(differs(&alone, &c, &[], &m), None, "{which}: {code:02x?}");
                    beside += (want.is_some() && jit.stats.given_up > 0) as u32;
                } else if !legacy {
                    let mut jit = Jit::new(false, 1).unwrap();
                    jit.ordered = true;
                    for _ in 0..2 {
                        both(&mut jit, &mut m, CODE, &begins);
                    }
                    refused += jit.stats.refused;
                }
            };
            if loose { with_loose(&mut one) } else { one() }
        }
        assert!(given_up > 200 && beside > 5 && refused > 10, "{given_up} {beside} {refused}");
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn a_run_says_no_invalid_operation_of_its_own() {
        // (R301, R234.) vfmadd231pd ymm1, ymm8, [rsi], seven of them, from YMM1
        // and YMM8 to YMM7 and YMM14: in one, nothing times infinity and an addend that is not a number,
        // of which x86 says no invalid operation and the host does. And one that is
        // said is kept: by the run itself (nothing times infinity, and a number),
        // or before it (in MXCSR).
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        for (op, double) in [(0xb8u8, true), (0xb8, false), (0x96, true), (0xae, false)] {
            let code: Vec<u8> = (1..8u8).flat_map(|r| {
                let mut c = vex3(2, 1, true, op, r, 7 + r, Err(0));
                c[2] |= (double as u8) << 7;
                c
            }).chain([0x0f, 0x05]).collect();
            assert_eq!(translate(&guest(&code, &[]), CODE, false).unwrap().runs.len(), 1);
            let (inf, nan) = if double { (f64::INFINITY.to_bits(), 0x7ff8_0000_0000_0011) } else { (0x3f80_0000_7f80_0000, 0x3f80_0000_7fc0_0011) };
            for bad in 1..8usize {
                for lane in 0..4 {
                    for (addend, before) in [(true, 0u32), (false, 0), (true, 1)] {
                        // Where the addend is: the register written (231), vvvv's
                        // (132), memory (213).
                        let z = [bad, 7 + bad, 99][match op { 0x96 => 1, 0xae => 2, _ => 0 }];
                        let mut regs = [[run_number(1, double); 4]; 16];
                        let mut data = [run_number(2, double); 4];
                        // The two that are multiplied.
                        let nothing = if double { 0 } else { 0x3f80_0000_0000_0000 };
                        let mut put = |r: usize, w: u64| if r == 99 { data[lane] = w } else { regs[r][lane] = w };
                        let (x, y) = match op { 0x96 => (bad, 99), 0xae => (bad, 7 + bad), _ => (7 + bad, 99) };
                        put(x, nothing);
                        put(y, inf);
                        if addend {
                            put(z, nan);
                        }
                        let mut m = guest(&code, &data.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>());
                        let mut jit = Jit::new(false, 1).unwrap();
                        let c = both(&mut jit, &mut m, CODE, &|c| {
                            for (r, w) in regs.iter().enumerate() {
                                (c.xmm[2 * r], c.xmm[2 * r + 1], c.ymm[2 * r], c.ymm[2 * r + 1]) = (w[0], w[1], w[2], w[3]);
                            }
                            c.reg[RSI] = DATA;
                            c.mxcsr |= before;
                        });
                        assert_eq!(jit.stats.given_up, 1);
                        assert_eq!(c.mxcsr & 1, (!addend) as u32 | before, "{op:x} {double} {bad} {lane}");
                    }
                }
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn a_run_given_up_leaves_the_cpu_as_the_run_found_it() {
        // (R301.) A block left by its run's look, and nothing done since: the CPU is
        // as the interpreter has it at the run's first instruction, the flags too
        // (as RFLAGS had them; the run's own additions write others).
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let mut dice = Dice(0x0bad_cafe_0bad_cafe);
        let (mut left, mut flags) = (0, 0);
        for which in 0..300 {
            let double = which % 3 != 0;
            let n = 20 + dice.roll(40);
            let code = run_program(&mut dice, n, double, usize::MAX, which % 4 == 0);
            let data: Vec<u8> = (0..512).flat_map(|i| run_number(i, double).to_le_bytes()).collect();
            let mut m = guest(&code, &data);
            let mut jit = Jit::new(false, 1).unwrap();
            assert!(jit.make(CODE, &mut m));
            let begins = |c: &mut Cpu| {
                run_begins(c, double);
                for i in 0..64 {
                    let to = if i < 32 { &mut c.xmm[i] } else { &mut c.ymm[i - 32] };
                    if i % 8 == which % 8 {
                        *to = if double { f64::NAN.to_bits() } else { f32::NAN.to_bits() as u64 };
                    }
                }
            };
            let Some(&run) = jit.blocks[0].runs.first() else { continue };
            let mut c = Cpu::new(CODE, DATA + 4096);
            begins(&mut c);
            // (To its end, where nothing that is no number goes into a sum.)
            let whole = jit.run_block(0, &mut c, &mut m).unwrap();
            if whole || jit.stats.given_up == 0 || c.rip != jit.blocks[0].at(run.first as usize) {
                continue;
            }
            let mut alone = Cpu::new(CODE, DATA + 4096);
            begins(&mut alone);
            for _ in 0..run.first {
                cpu::step(&mut alone, &mut m).unwrap();
            }
            cpu::settle(&mut c);
            // (What the run raised stays raised: it will raise it again.)
            c.mxcsr = alone.mxcsr;
            // (Before the run an addition whose flags are written over may have left
            // none.)
            if run.first > 0 {
                c.rflags = alone.rflags;
            }
            assert_eq!(differs(&alone, &c, &[], &m), None, "{which}: {code:02x?}");
            left += 1;
            flags += (run.first == 0 && run.record) as u32;
        }
        assert!(left > 100 && flags > 20, "{left} {flags}");
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn what_a_run_has_looked_at_is_known_and_no_more() {
        // (R301.) Seven sums into XMM1 to XMM7; a store, which ends the run; and an
        // FMA whose addend is one of them, in an element where nothing is multiplied
        // by infinity. Where the addend there is not a number the host is not to be
        // asked (R234), and that is so where the sums are legacy ones (the upper
        // half is not theirs), and where they are of the other precision (a double
        // that is a number, and half of it none as a single).
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let store = [0xc5u8, 0xfd, 0x11, 0x66, 0x40]; // vmovupd [rsi + 64], ymm4
        let cases: [(bool, bool, u64); 3] = [
            // Legacy sums of doubles, then an FMA of doubles at 256 bits.
            (true, true, 0x7ff8_0000_0000_0011),
            // Sums of doubles at 256 bits, then an FMA of singles.
            (false, false, 0x3ff0_0000_7fc0_0011),
            // And one of doubles: known, and a number.
            (false, true, 0x3ff0_0000_7fc0_0011),
        ];
        for (legacy, double, odd) in cases {
            let mut code = Vec::new();
            for r in 1..8u8 {
                code.extend(if legacy { vec![0x66, 0x41, 0x0f, 0x58, 0xc1 | r << 3] } else { vex3(1, 1, true, 0x58, r, r, Ok(9)) });
            }
            code.extend(store);
            let mut fma = vex3(2, 1, true, 0xb8, 1, 10, Ok(11));
            fma[2] |= (double as u8) << 7;
            code.extend(fma);
            code.extend([0x0f, 0x05]);
            assert_eq!(translate(&guest(&code, &[]), CODE, false).unwrap().runs.len(), 1);
            let mut m = guest(&code, &[0; 256]);
            let mut jit = Jit::new(false, 1).unwrap();
            both(&mut jit, &mut m, CODE, &|c| {
                for i in 0..16 {
                    for w in [2 * i, 2 * i + 1] {
                        // YMM9 is nothing, so that the sums are what they were.
                        let (low, high) = match i {
                            1 => (if legacy { 1.0f64.to_bits() } else { odd }, odd),
                            9 | 10 => (0, 0),
                            11 if double => (f64::INFINITY.to_bits(), f64::INFINITY.to_bits()),
                            // (Only where the addend is none: elsewhere it is invalid.)
                            11 => (0x7f80_0000, 0x7f80_0000),
                            _ => (1.0f64.to_bits(), 1.0f64.to_bits()),
                        };
                        (c.xmm[w], c.ymm[w]) = (low, high);
                    }
                }
                if legacy {
                    // (Nothing invalid but where the addend is none.)
                    (c.xmm[22], c.xmm[23]) = (0, 0);
                }
                c.reg[RSI] = DATA;
            });
            assert_eq!(jit.stats.given_up, 0);
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn a_run_looks_at_every_half_it_owes() {
        // (R301.) Fifteen sums at 256 bits, more than there are registers for the
        // upper halves, so that some are read back for the look; and one element of
        // one sum that is not a number, each in its turn. The run is given up for
        // every one of them, and for none without. In the second order the upper
        // halves of YMM0 and YMM1, the first two looked at, are both read back.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let orders = [[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14], [0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 1, 12, 13, 14]];
        for (double, order) in [(true, orders[0]), (true, orders[1]), (false, orders[0]), (false, orders[1])] {
            let mut code = Vec::new();
            for r in order {
                code.extend(vex3(1, double as u8, true, 0x58, r, r, Ok(15)));
            }
            code.extend([0x0f, 0x05]);
            let runs = translate(&guest(&code, &[]), CODE, false).unwrap().runs;
            assert_eq!((runs.len(), runs[0].many), (1, 15));
            for odd in 0..61 {
                let mut m = guest(&code, &[0; 256]);
                let mut jit = Jit::new(false, 1).unwrap();
                both(&mut jit, &mut m, CODE, &|c| {
                    run_begins(c, double);
                    for w in 0..64 {
                        let to = if w < 32 { &mut c.xmm[w] } else { &mut c.ymm[w - 32] };
                        *to = if double { 1.0f64.to_bits() } else { 0x3f80_0000_3f80_0000 };
                    }
                    if odd < 60 {
                        let (i, w) = (odd / 4, odd % 4);
                        let to = if w < 2 { &mut c.xmm[2 * i + w] } else { &mut c.ymm[2 * i + w - 2] };
                        *to = if double { 0x7ff8_0000_0000_0011 } else { 0x3f80_0000_7fc0_0011 };
                    }
                });
                assert_eq!(jit.stats.given_up, (odd < 60) as u64, "{double} {odd}");
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn an_invalid_operation_before_a_run_is_not_the_runs_to_take_back() {
        // (R301.) vcmpltpd ymm15, ymm14, ymm14, which is invalid where YMM14 is not a
        // number and stays in generated code; and a run given up for an addend that
        // is not a number, with nothing invalid in it. vmovupd [rsi + 64], ymm15 is
        // between, or nothing.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        for between in [false, true] {
            let mut code = vex3(1, 1, true, 0xc2, 15, 14, Ok(14));
            code.push(1);
            if between {
                code.extend([0xc5, 0x7d, 0x11, 0x7e, 0x40]);
            }
            for r in 1..8u8 {
                code.extend(vex3(1, 1, true, 0x58, r, r, Ok(9)));
            }
            code.extend([0x0f, 0x05]);
            for (first, second) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut m = guest(&code, &[0; 256]);
                let mut jit = Jit::new(false, 1).unwrap();
                let c = both(&mut jit, &mut m, CODE, &|c| {
                    run_begins(c, true);
                    if first {
                        c.ymm[2 * 14] = 0x7ff8_0000_0000_0011;
                    }
                    if second {
                        c.ymm[2 * 5] = 0x7ff8_0000_0000_0011;
                    }
                });
                assert_eq!((c.mxcsr & 1, jit.stats.given_up), (first as u32, second as u64));
            }
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn a_run_is_kept_with_its_block_and_not_taken_once_given_up() {
        // (R301.) What a block says of its runs is in the cache of translations with
        // it; and an entry is as long as it says.
        use crate::jit::cache;
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let code = run_program(&mut Dice(77), 40, true, usize::MAX, false);
        let m = guest(&code, &[]);
        let built = translate(&m, CODE, false).unwrap();
        assert!(!built.runs.is_empty());
        let e = cache::entry(CODE, &built, &m).unwrap();
        let back = cache::read(&e, &m).unwrap();
        assert_eq!((&back.runs, &back.words, &back.starts), (&built.runs, &built.words, &built.starts));
        let again = [(cache::key(CODE, false), e.clone()), (cache::key(CODE + 1, false), e.clone())];
        let file = cache::merged(&[], 0, &again).unwrap();
        let file = cache::merged(&file, 2, &again[..1]).unwrap();
        assert_eq!(cache::find_in(&file, 2, cache::key(CODE + 1, false), &m).unwrap().runs, built.runs);
        let mut jit = Jit::new(false, 1).unwrap();
        assert!(!jit.holds_refused(&built));
        jit.given_up.insert(built.starts[built.runs[0].first as usize].1);
        assert!(jit.holds_refused(&built));
        // And none is made of an instruction that was given up.
        let runs = |given_up: &translate::Refused| translate::translate_with(&m, CODE, false, false, &Default::default(), given_up, &mut Default::default()).unwrap();
        assert!(runs(&no_runs(&code)).runs.is_empty());
        let without = runs(&jit.given_up);
        for run in &without.runs {
            let of = run.first as usize..(run.first + run.many) as usize;
            assert!(without.starts[of].iter().all(|s| !jit.given_up.contains(&s.1)));
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn what_is_not_a_number_is_made_as_x86_makes_it_without_leaving() {
        // (R298.) ADD, SUB, MUL, DIV and SQRT of one double and of one single, of
        // registers every way they can be one, of the upper eight, and with the
        // operand in memory, legacy and behind VEX; of every two of these, so that
        // what is not a number is either operand, both (and which of two is told
        // by what it carries and by its sign), or made of two that are. Held to the
        // interpreter, MXCSR too, and no block is left for it. After each, MULSD
        // (MULSS) by a number, which hands on what was made.
        let doubles: [u64; 12] = [
            0, 1 << 63, 1.5f64.to_bits(), (-3.0f64).to_bits(), f64::INFINITY.to_bits(), f64::NEG_INFINITY.to_bits(), 1, 0x7fef_ffff_ffff_ffff,
            0x7ff8_0000_0000_0011, 0xfff8_0000_0000_0012, 0x7ff0_0000_0000_0013, 0xfff4_0000_0000_0014,
        ];
        let singles: [u32; 12] = [
            0, 1 << 31, 1.5f32.to_bits(), (-3.0f32).to_bits(), f32::INFINITY.to_bits(), f32::NEG_INFINITY.to_bits(), 1, 0x7f7f_ffff, 0x7fc0_0011, 0xffc0_0012, 0x7f80_0013,
            0xffa0_0014,
        ];
        for double in [true, false] {
            let pre = if double { 0xf2u8 } else { 0xf3 };
            let mut code = Vec::new();
            let mut programs = Vec::new();
            for op in [0x58u8, 0x59, 0x5c, 0x5e, 0x51] {
                // op xmm1, xmm2; xmm1, xmm1; xmm1, [rsi + 8]; xmm9, xmm10.
                let legacy: [&[u8]; 4] = [&[0x0f, op, 0xca], &[0x0f, op, 0xc9], &[0x0f, op, 0x4e, 8], &[0x45, 0x0f, op, 0xca]];
                for (i, one) in legacy.into_iter().enumerate() {
                    programs.push(CODE + code.len() as u64);
                    code.push(pre);
                    code.extend(one);
                    code.extend(if i == 3 { vec![pre, 0x45, 0x0f, 0x59, 0xcf] } else { vec![pre, 0x41, 0x0f, 0x59, 0xcf] });
                    code.extend([0x0f, 0x05]);
                }
                for (reg, v, rm) in [(3, 1, Ok(2)), (1, 1, Ok(2)), (2, 1, Ok(2)), (1, 1, Ok(1)), (3, 1, Err(8)), (11, 9, Ok(10))] {
                    programs.push(CODE + code.len() as u64);
                    code.extend(vex3(1, if double { 3 } else { 2 }, false, op, reg, v, rm));
                    code.extend([0x0f, 0x05]);
                }
            }
            let mut m = guest(&code, &[0; 64]);
            for check in [true, false] {
                let mut jit = Jit::new(check, 1).unwrap();
                for a in 0..12 {
                    for b in 0..12 {
                        let of = |i: usize| if double { doubles[i] } else { singles[i] as u64 | 0xabcd_0123 << 32 };
                        m.write_bytes(DATA + 8, &of(b).to_le_bytes()).unwrap();
                        for &rip in &programs {
                            both(&mut jit, &mut m, rip, &|c| {
                                for r in 0..16 {
                                    (c.xmm[2 * r], c.xmm[2 * r + 1]) = (of(if r == 2 || r == 10 { b } else { a }), 0x1234_5678_9abc_def0 + r as u64);
                                }
                                c.xmm[30] = if double { 2.0f64.to_bits() } else { 2.0f32.to_bits() as u64 };
                                c.reg[RSI] = DATA;
                            });
                        }
                    }
                }
                assert!(jit.stats.entered as usize >= programs.len() * 144);
                assert_eq!(jit.stats.left_for_interpreter, 0);
            }
        }
        // Said outright: nothing by nothing is the one with its sign set, and the
        // operation is said to be invalid; a quiet one is handed on and nothing is
        // said.
        let code = [0xf2, 0x0f, 0x5e, 0xca, 0x0f, 0x05];
        let (c, _) = checked(&code, &[], &|c| c.xmm[2] = 0);
        assert_eq!((c.xmm[2], c.mxcsr & 0x3f), (0xfff8_0000_0000_0000, 1));
        let (c, _) = checked(&code, &[], &|c| (c.xmm[2], c.xmm[4]) = (1.0f64.to_bits(), 0x7ff8_0000_0000_0007));
        assert_eq!((c.xmm[2], c.mxcsr & 0x3f), (0x7ff8_0000_0000_0007, 0));
    }

    /// Instructions that write YMM1 or a part of it, in every way there is, and some
    /// that write none of it (R297, R299).
    const WRITERS: &[(&[u8], &str)] = &[
        (&[0xc5, 0xfd, 0x28, 0xce], "vmovapd ymm1, ymm6"),
        (&[0xc5, 0xf9, 0x28, 0xce], "vmovapd xmm1, xmm6"),
        (&[0x66, 0x0f, 0x28, 0xce], "movapd xmm1, xmm6"),
        (&[0xf2, 0x0f, 0x10, 0x0e], "movsd xmm1, qword ptr [rsi]"),
        (&[0x66, 0x0f, 0x12, 0x0e], "movlpd xmm1, qword ptr [rsi]"),
        (&[0x66, 0x0f, 0x16, 0x0e], "movhpd xmm1, qword ptr [rsi]"),
        (&[0x0f, 0x12, 0xce], "movhlps xmm1, xmm6"),
        (&[0x0f, 0x16, 0xce], "movlhps xmm1, xmm6"),
        (&[0xf2, 0x0f, 0x10, 0xce], "movsd xmm1, xmm6"),
        (&[0xc4, 0xe3, 0x75, 0x18, 0xce, 0x01], "vinsertf128 ymm1, ymm1, xmm6, 1"),
        (&[0xc4, 0xe3, 0x75, 0x18, 0xce, 0x00], "vinsertf128 ymm1, ymm1, xmm6, 0"),
        (&[0xc4, 0xe3, 0x75, 0x18, 0x0e, 0x01], "vinsertf128 ymm1, ymm1, xmmword ptr [rsi], 1"),
        (&[0xc4, 0xe2, 0x7d, 0x19, 0x0e], "vbroadcastsd ymm1, qword ptr [rsi]"),
        (&[0xc4, 0xe2, 0x7d, 0x1a, 0x0e], "vbroadcastf128 ymm1, xmmword ptr [rsi]"),
        (&[0xc5, 0xfd, 0x10, 0x0e], "vmovupd ymm1, ymmword ptr [rsi]"),
        (&[0xc5, 0xf9, 0x10, 0x0e], "vmovupd xmm1, xmmword ptr [rsi]"),
        (&[0xc4, 0xe3, 0x4d, 0x06, 0xce, 0x01], "vperm2f128 ymm1, ymm6, ymm6, 1"),
        (&[0xc4, 0xe3, 0x75, 0x06, 0xce, 0x20], "vperm2f128 ymm1, ymm1, ymm6, 0x20"),
        (&[0xc4, 0xe3, 0x75, 0x06, 0xce, 0x30], "vperm2f128 ymm1, ymm1, ymm6, 0x30"),
        (&[0xc5, 0xcd, 0x14, 0xce], "vunpcklpd ymm1, ymm6, ymm6"),
        (&[0xc5, 0xcd, 0x15, 0xce], "vunpckhpd ymm1, ymm6, ymm6"),
        (&[0xc5, 0xcd, 0x56, 0xce], "vorpd ymm1, ymm6, ymm6"),
        (&[0xc5, 0xcd, 0x54, 0xce], "vandpd ymm1, ymm6, ymm6"),
        (&[0xc5, 0xcd, 0xeb, 0xce], "vpor ymm1, ymm6, ymm6"),
        (&[0x66, 0x0f, 0xeb, 0xce], "por xmm1, xmm6"),
        (&[0xc4, 0xe3, 0x75, 0x0d, 0xce, 0x08], "vblendpd ymm1, ymm1, ymm6, 8"),
        (&[0xc4, 0xe3, 0x75, 0x0d, 0xce, 0x01], "vblendpd ymm1, ymm1, ymm6, 1"),
        (&[0xc4, 0xe3, 0x75, 0x4b, 0xce, 0x60], "vblendvpd ymm1, ymm1, ymm6, ymm6"),
        (&[0xc4, 0xe3, 0xfd, 0x00, 0xce, 0x4e], "vpermq ymm1, ymm6, 0x4e"),
        (&[0xc4, 0xe3, 0x7d, 0x05, 0xce, 0x05], "vpermilpd ymm1, ymm6, 5"),
        (&[0xc5, 0xcd, 0xc6, 0xce, 0x05], "vshufpd ymm1, ymm6, ymm6, 5"),
        (&[0xc5, 0xff, 0x12, 0xce], "vmovddup ymm1, ymm6"),
        (&[0xc4, 0xe2, 0x4d, 0x2d, 0x0e], "vmaskmovpd ymm1, ymm6, ymmword ptr [rsi]"),
        (&[0xc5, 0xfc, 0x5a, 0xce], "vcvtps2pd ymm1, xmm6"),
        (&[0xc5, 0xf5, 0x73, 0xfe, 0x00], "vpslldq ymm1, ymm6, 0"),
        (&[0x66, 0x48, 0x0f, 0x6e, 0xc8], "movq xmm1, rax"),
        (&[0x66, 0x48, 0x0f, 0x3a, 0x22, 0xc8, 0x01], "pinsrq xmm1, rax, 1"),
        (&[0xc5, 0x9d, 0xef, 0xce], "vpxor ymm1, ymm6, ymm12"),
        (&[0xc5, 0xcd, 0x5f, 0xce], "vmaxpd ymm1, ymm6, ymm6"),
        (&[0x66, 0x0f, 0x5f, 0xce], "maxpd xmm1, xmm6"),
        (&[0xc4, 0xc1, 0x4d, 0x5c, 0xcc], "vsubpd ymm1, ymm6, ymm12"),
        (&[0x66, 0x0f, 0x59, 0xcc], "mulpd xmm1, xmm4"),
        (&[0xc5, 0xcb, 0x59, 0xcc], "vmulsd xmm1, xmm6, xmm4"),
        (&[0xc4, 0xe3, 0xf1, 0x22, 0xc8, 0x00], "vpinsrq xmm1, xmm1, rax, 0"),
        (&[0xc4, 0xe3, 0x4d, 0x0f, 0xce, 0x08], "vpalignr ymm1, ymm6, ymm6, 8"),
        (&[0xc4, 0xe3, 0x7d, 0x19, 0xf1, 0x01], "vextractf128 xmm1, ymm6, 1"),
        (&[0x66, 0x0f, 0x6d, 0xce], "punpckhqdq xmm1, xmm6"),
        (&[0x66, 0x0f, 0xc6, 0xce, 0x01], "shufpd xmm1, xmm6, 1"),
        (&[0x66, 0x0f, 0x70, 0xce, 0x4e], "pshufd xmm1, xmm6, 0x4e"),
        (&[0xc5, 0x9d, 0xd4, 0xce], "vpaddq ymm1, ymm6, ymm12"),
        (&[0xc5, 0xcd, 0x76, 0xce], "vpcmpeqd ymm1, ymm6, ymm6"),
        (&[0xc5, 0xf5, 0x57, 0xc9], "vxorpd ymm1, ymm1, ymm1"),
        (&[0xc5, 0xf8, 0x77], "vzeroupper"),
        (&[0x90], "nop"),
        (&[0x48, 0x83, 0xc0, 0x01], "add rax, 1"),
        (&[0x66, 0x0f, 0x28, 0xf9], "movapd xmm7, xmm1"),
        (&[0x66, 0x0f, 0x11, 0x4e, 0x40], "movupd xmmword ptr [rsi + 64], xmm1"),
        (&[0xc5, 0xfd, 0x11, 0x4e, 0x40], "vmovupd ymmword ptr [rsi + 64], ymm1"),
        (&[0xf2, 0x0f, 0x11, 0x4e, 0x40], "movsd qword ptr [rsi + 64], xmm1"),
        (&[0xc5, 0xfd, 0x28, 0xf9], "vmovapd ymm7, ymm1"),
        (&[0x0f, 0x18, 0x0e], "prefetcht0 byte ptr [rsi]"),
        (&[0x66, 0x0f, 0x2e, 0xcc], "ucomisd xmm1, xmm4"),
    ];

    #[test]
    fn a_store_is_the_interpreters_only_where_it_lies_across_two_pages() {
        // (R300.) vmovups [rsi], ymm1 and the masked stores of 32 bytes and of 16, at
        // every address about the end of a page and about the middle of one.
        let stores: [(&[u8], u64); 3] = [
            (&[0xc5, 0xfc, 0x11, 0x0e], 32),
            (&[0xc4, 0xe2, 0x6d, 0x2e, 0x0e], 32), // vmaskmovps [rsi], ymm2, ymm1
            (&[0xc4, 0xe2, 0x69, 0x2e, 0x0e], 16), // vmaskmovps [rsi], xmm2, xmm1
        ];
        for (store, bytes) in stores {
            let mut m = guest(&[store, &[0x0f, 0x05]].concat(), &[]);
            m.map(DATA + 4096, 8192, R | W).unwrap();
            let mut jit = Jit::new(false, 1).unwrap();
            let mut left = |at: u64| {
                let before = jit.stats.left_for_interpreter;
                both(&mut jit, &mut m, CODE, &|c| {
                    (c.xmm[2], c.xmm[3], c.ymm[2], c.ymm[3]) = (telling(1), telling(2), telling(3), telling(4));
                    (c.xmm[4], c.xmm[5], c.ymm[4], c.ymm[5]) = (u64::MAX, u64::MAX, u64::MAX, u64::MAX);
                    c.reg[RSI] = DATA + at;
                });
                jit.stats.left_for_interpreter - before
            };
            let within = left(0);
            for end in [2048u64, 4096, 6144, 8192] {
                for at in end - 40..end + 4 {
                    let across = at >> 12 != (at + bytes - 1) >> 12;
                    assert_eq!(left(at), within + across as u64, "{store:02x?} at {at:#x}");
                }
            }
        }
    }

    #[test]
    fn every_order_of_four_elements_and_every_blend() {
        // (R300.) PSHUFD, SHUFPS, SHUFPD, VPERMILPS, VPERMQ, BLENDPS, BLENDPD and
        // VPBLENDD by every byte, at both widths, the register written being none,
        // one or both of those read, and with the operand in memory.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for byte in 0..=255u8 {
            let mut add = |form: Vec<u8>| {
                programs.push(CODE + code.len() as u64);
                code.extend(form);
                code.extend([byte, 0x0f, 0x05]);
            };
            // pshufd, shufps and shufpd xmm1, xmm2, and of XMM1 itself.
            for rm in [0xca, 0xc9] {
                add(vec![0x66, 0x0f, 0x70, rm]);
                add(vec![0x0f, 0xc6, rm]);
                add(vec![0x66, 0x0f, 0xc6, rm]);
            }
            for long in [false, true] {
                for (reg, v, rm) in [(1, 2, Ok(3)), (1, 1, Ok(3)), (1, 2, Ok(1)), (1, 2, Ok(2)), (1, 1, Ok(1)), (1, 2, Err(8))] {
                    for (map, pre, op) in [(1, 0, 0xc6), (1, 1, 0xc6), (3, 1, 0x0c), (3, 1, 0x0d), (3, 1, 0x02)] {
                        add(vex3(map, pre, long, op, reg, v, rm));
                    }
                }
                for (reg, rm) in [(1, Ok(3)), (1, Ok(1)), (1, Err(8))] {
                    add(vex3(1, 1, long, 0x70, reg, 0, rm));
                    add(vex3(3, 1, long, 0x04, reg, 0, rm));
                    if long {
                        for op in [0x00, 0x01] {
                            let mut form = vex3(3, 1, true, op, reg, 0, rm);
                            form[2] |= 0x80;
                            add(form);
                        }
                    }
                }
            }
        }
        let data: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37) ^ 0x5a).collect();
        let mut m = guest(&code, &data);
        let mut jit = Jit::new(false, 1).unwrap();
        for &rip in &programs {
            both(&mut jit, &mut m, rip, &|c| {
                for i in 0..32 {
                    c.xmm[i] = telling(100 + i as u64);
                    c.ymm[i] = telling(777 + i as u64);
                }
                c.reg[RSI] = DATA;
            });
        }
        assert!(jit.stats.entered as usize >= programs.len());
        // How long they are: an order of one register's elements is one of the
        // host's instructions, or two, or three for a few; those it has are one.
        let words = |code: &[u8]| translate(&guest(&[code, &[0x0f, 0x05]].concat(), &[]), CODE, false).unwrap().body as usize;
        let none = words(&[0x0f, 0x28, 0xca]) - 1; // (movaps xmm1, xmm2)
        let mut many = [0; 8];
        for byte in 0..=255u8 {
            many[words(&[0x66, 0x0f, 0x70, 0xca, byte]) - none] += 1;
        }
        assert_eq!(many, [0, 17, 194, 44, 1, 0, 0, 0], "pshufd by its instructions");
        for byte in [0x00, 0x44, 0x4e, 0x50, 0x88, 0xa0, 0xb1, 0xdd, 0xe4, 0xee, 0xf5, 0xfa, 0xff, 0x39, 0x93] {
            assert_eq!(words(&[0x66, 0x0f, 0x70, 0xca, byte]) - none, 1, "{byte:#x}");
        }
        for byte in 0..16u8 {
            // blendps xmm1, xmm2: one put in of one or of two, or two put in.
            let puts = [0, 1, 1, 1, 1, 2, 2, 2, 1, 2, 2, 2, 1, 2, 2, 1][byte as usize];
            assert_eq!(words(&[0x66, 0x0f, 0x3a, 0x0c, 0xca, byte]) - none, puts, "{byte:#x}");
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn a_comparison_looks_at_nothing_and_says_nothing_of_its_operands() {
        // (R300.) A comparison of a kind that asks for numbers, with YMM1 (or its
        // lower half) first, second or both; one of these; and another such, or an
        // FMA with YMM1 for its addend. What is not a number comes into YMM1 by what
        // is between, or is there from the start, in one element or in all. (R309:
        // a comparison looks at nothing, so nothing is known of its operands after
        // it, and the FMA looks at its addend whatever came before.)
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        // vcmppd (or vcmpps) reg, v, rm, kind.
        let cmp = |pre: u8, long: bool, reg: u8, v: u8, rm: Result<u8, u8>, kind: u8| [vex3(1, pre, long, 0xc2, reg, v, rm), vec![kind]].concat();
        let firsts = [cmp(1, true, 7, 1, Ok(2), 29), cmp(1, false, 7, 2, Ok(1), 8), cmp(1, true, 7, 1, Ok(1), 17), cmp(0, true, 7, 1, Ok(2), 30)];
        let seconds = [
            cmp(1, true, 5, 1, Ok(2), 29),
            cmp(1, true, 5, 1, Err(96), 24),
            cmp(1, false, 5, 2, Ok(1), 12),
            cmp(1, true, 1, 1, Ok(1), 8),
            cmp(0, true, 5, 1, Ok(2), 26),
            vec![0xc4, 0xe2, 0xed, 0xb8, 0xcb], // vfmadd231pd ymm1, ymm2, ymm3
        ];
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for first in &firsts {
            for &(x, _) in WRITERS {
                for second in &seconds {
                    programs.push(CODE + code.len() as u64);
                    code.extend([&first[..], x, second, &[0x0f, 0x05]].concat());
                }
            }
        }
        const BAD: u64 = 0x7ff8_0000_7fc0_0001;
        let one = 1.0f64.to_bits();
        let four = |mask: u8| [0, 1, 2, 3].map(|i| if mask >> i & 1 == 1 { BAD } else { one });
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        for bad in [0u8, 1, 2, 4, 8, 15] {
            for there in [0, bad] {
                let data: Vec<u8> = [four(bad), four(bad), four(0), four(0)].concat().iter().flat_map(|w| w.to_le_bytes()).collect();
                for &rip in &programs {
                    m.write_bytes(DATA, &data).unwrap();
                    both(&mut jit, &mut m, rip, &|c| {
                        for r in 0..16 {
                            let w = match r {
                                1 => four(there),
                                6 => four(bad),
                                _ => [one; 4],
                            };
                            (c.xmm[2 * r], c.xmm[2 * r + 1], c.ymm[2 * r], c.ymm[2 * r + 1]) = (w[0], w[1], w[2], w[3]);
                        }
                        c.reg[RSI] = DATA;
                        c.reg[crate::cpu::RAX] = BAD;
                    });
                }
            }
        }
        assert!(jit.stats.entered as usize >= programs.len());
        // No kind has a look or a jump, of registers or of memory; and what the two
        // that numpy's code for AVX2 asks for take over a kind that is the host's
        // (one word for each half): LT_OQ three more for each half, LE_OQ one.
        let whole = |code: &[&[u8]]| [&code.concat()[..], &[0x0f, 0x05]].concat();
        for kind in 0..32 {
            assert_eq!(checks_in(&whole(&[&cmp(1, true, 7, 1, Ok(2), kind), &cmp(0, false, 5, 1, Err(96), kind)]), false), 0, "{kind}");
        }
        let words = |kind: u8| {
            let code = whole(&[&cmp(1, true, 7, 1, Ok(2), kind)]);
            translate::translate_with(&guest(&code, &[]), CODE, false, false, &Default::default(), &no_runs(&code), &mut Default::default()).unwrap().words.len()
        };
        assert_eq!(words(17) - words(13), 6);
        assert_eq!(words(18) - words(13), 2);
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn a_table_is_looked_up_by_the_numbers_as_they_are() {
        // (R299.) vpermd ymm7, ymm1, ymm8; one of these; vpermd ymm5, ymm1, ymm9;
        // vpermps ymm3, ymm1, [rsi]; and the same with the last two into YMM1
        // itself. The numbers of bytes made for the first serve the others only if
        // YMM1 is what it was.
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        let lookup = |op: u8, reg: u8, table: Result<u8, u8>| vex3(2, 1, true, op, reg, 1, table);
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for &(x, _) in WRITERS {
            for (first, second) in [(5, 3), (1, 1), (5, 1)] {
                programs.push(CODE + code.len() as u64);
                code.extend([&lookup(0x36, 7, Ok(8)), x, &lookup(0x36, first, Ok(9)), &lookup(0x16, second, Err(0)), &lookup(0x36, 2, Ok(8)), &[0x0f, 0x05]].concat());
            }
        }
        let data: Vec<u8> = (0..128u8).map(|i| i.wrapping_mul(37) ^ 0x5a).collect();
        let mut m = guest(&code, &data);
        for check in [true, false] {
            let mut jit = Jit::new(check, 1).unwrap();
            for seed in 1..6u64 {
                for &rip in &programs {
                    m.write_bytes(DATA, &data).unwrap();
                    both(&mut jit, &mut m, rip, &|c| {
                        for i in 0..32 {
                            c.xmm[i] = telling(seed * 100 + i as u64);
                            c.ymm[i] = telling(seed * 777 + i as u64);
                        }
                        c.reg[RSI] = DATA;
                        c.reg[crate::cpu::RAX] = 0x0000_0003_0000_0006;
                    });
                }
            }
            assert!(jit.stats.entered as usize >= programs.len());
        }
        // How long a second lookup is, after what writes YMM1 and what does not.
        let words = |x: &str| {
            let x = WRITERS.iter().find(|w| w.1 == x).unwrap().0;
            let of = |code: &[&[u8]]| translate(&guest(&code.concat(), &[]), CODE, false).unwrap().body as usize;
            let begun: [&[u8]; 2] = [&lookup(0x36, 7, Ok(8)), x];
            of(&[begun[0], begun[1], &lookup(0x36, 5, Ok(9)), &[0x0f, 0x05]]) - of(&[begun[0], begun[1], &[0x0f, 0x05]])
        };
        for x in ["nop", "add rax, 1", "vmovapd ymm7, ymm1", "vmovupd ymmword ptr [rsi + 64], ymm1", "movapd xmm7, xmm1"] {
            assert!(words(x) <= 6, "{x}: {}", words(x));
        }
        for x in ["vmovapd ymm1, ymm6", "pinsrq xmm1, rax, 1", "vinsertf128 ymm1, ymm1, xmm6, 1", "vzeroupper", "movsd xmm1, qword ptr [rsi]"] {
            assert!(words(x) >= 13, "{x}: {}", words(x));
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn what_is_known_to_be_a_number_is_one_still() {
        // (R297.) An operation that writes YMM1 (or its lower half); one of these;
        // and an FMA with YMM1 for its addend. The FMA's look at the addend is left
        // out only where YMM1 is known to hold numbers: if it is not so, nothing
        // times infinity beside it says an invalid operation that x86 does not say
        // (in an element where the addend is not a number).
        let between = WRITERS;
        let makers: [&[u8]; 6] = [
            &[0xc5, 0xdd, 0x58, 0xcd],       // vaddpd ymm1, ymm4, ymm5
            &[0xc5, 0xd9, 0x58, 0xcd],       // vaddpd xmm1, xmm4, xmm5
            &[0x66, 0x0f, 0x58, 0xcc],       // addpd xmm1, xmm4
            &[0xc4, 0xe2, 0xdd, 0xa8, 0xcd], // vfmadd213pd ymm1, ymm4, ymm5
            &[0xc4, 0xe2, 0xd9, 0xa8, 0xcd], // vfmadd213pd xmm1, xmm4, xmm5
            &[0xc5, 0xfd, 0x51, 0xcc],       // vsqrtpd ymm1, ymm4
        ];
        let fmas: [&[u8]; 6] = [
            &[0xc4, 0xe2, 0xed, 0xb8, 0xcb], // vfmadd231pd ymm1, ymm2, ymm3
            &[0xc4, 0xe2, 0xe9, 0xb8, 0xcb], // vfmadd231pd xmm1, xmm2, xmm3
            &[0xc4, 0xe2, 0xf5, 0x98, 0xd3], // vfmadd132pd ymm2, ymm1, ymm3
            &[0xc4, 0xe2, 0xe5, 0xa8, 0xd1], // vfmadd213pd ymm2, ymm3, ymm1
            &[0xc4, 0xe2, 0xe5, 0xa7, 0xd1], // vfmsubadd213pd ymm2, ymm3, ymm1
            &[0xc4, 0xe2, 0xe1, 0xac, 0xd1], // vfnmadd213pd xmm2, xmm3, xmm1
        ];
        crate::cpu::HASWELL_HERE.with(|h| h.set(true));
        const BAD: u64 = 0xfff8_0000_0000_0001;
        let one = 1.0f64.to_bits();
        // Elements by a mask's bits: `there` where a bit is set, else `else_`.
        let four = |mask: u8, there: u64, else_: u64| [0, 1, 2, 3].map(|i| if mask >> i & 1 == 1 { there } else { else_ });
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for maker in makers {
            for &(x, name) in between {
                for fma in fmas {
                    programs.push((CODE + code.len() as u64, name));
                    code.extend([maker, x, fma, &[0x0f, 0x05]].concat());
                }
            }
        }
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        jit.given_up = no_runs(&code);
        for bad in [1u8, 2, 4, 8, 15] {
            for invalid in [1u8, 2, 4, 8, 15] {
                let data = [four(bad, BAD, one), four(bad, BAD, one)].concat();
                for &(rip, _name) in &programs {
                    m.write_bytes(DATA, &data.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
                    both(&mut jit, &mut m, rip, &|c| {
                        let inf = f64::INFINITY.to_bits();
                        for (r, w) in [(1, [one; 4]), (2, four(invalid, 0, one)), (3, four(invalid, inf, one)), (4, [one; 4]), (5, [one; 4]), (6, four(bad, BAD, one)), (12, [0; 4])] {
                            (c.xmm[2 * r], c.xmm[2 * r + 1], c.ymm[2 * r], c.ymm[2 * r + 1]) = (w[0], w[1], w[2], w[3]);
                        }
                        c.reg[RSI] = DATA;
                        c.reg[crate::cpu::RAX] = BAD;
                    });
                }
            }
        }
        assert!(jit.stats.entered as usize >= programs.len());
        // How many checks there are: those of the operation, one for what the FMA
        // makes, and one for its addend where YMM1 (or the half of it that is not
        // known) may hold something else by then.
        let count = |maker: usize, name: &str, fma: usize| {
            let x = between.iter().find(|b| b.1 == name).unwrap().0;
            checks_in(&[makers[maker], x, fmas[fma], &[0x0f, 0x05]].concat(), false) - checks_in(&[makers[maker], &[0x0f, 0x05]].concat(), false)
        };
        // (What a sum or a root makes is not known to be numbers since R303, nor
        // what an FMA makes since R306: what is none is made in place there. So
        // the addend is looked at after any of them; what is known is what a run
        // has looked at, R301.)
        for maker in 0..makers.len() {
            for fma in 0..fmas.len() {
                for name in ["nop", "add rax, 1", "movapd xmm7, xmm1", "movupd xmmword ptr [rsi + 64], xmm1", "vmovupd ymmword ptr [rsi + 64], ymm1", "movsd qword ptr [rsi + 64], xmm1", "prefetcht0 byte ptr [rsi]", "vmovapd ymm1, ymm6", "movsd xmm1, qword ptr [rsi]", "pinsrq xmm1, rax, 1", "vbroadcastsd ymm1, qword ptr [rsi]", "vperm2f128 ymm1, ymm6, ymm6, 1", "vinsertf128 ymm1, ymm1, xmm6, 1"] {
                    assert_eq!(count(maker, name, fma), 2, "{maker} {name} {fma}");
                }
            }
        }
        // Numbers as doubles may be none as singles, and the other way: vaddpd
        // ymm1, ymm9, ymm10 and vfmadd231ps ymm1, ymm2, ymm11; vaddps and
        // vfmadd231pd ymm1, ymm2, ymm3.
        let others: [&[u8]; 2] = [
            &[0xc4, 0xc1, 0x35, 0x58, 0xca, 0xc4, 0xc2, 0x6d, 0xb8, 0xcb, 0x0f, 0x05],
            &[0xc4, 0xc1, 0x34, 0x58, 0xca, 0xc4, 0xe2, 0xed, 0xb8, 0xcb, 0x0f, 0x05],
        ];
        for code in others {
            assert_eq!(checks_in(code, false), 3);
            let mut jit = Jit::new(false, 1).unwrap();
            both(&mut jit, &mut guest(code, &[]), CODE, &|c| {
                // (A double whose lower half is a quiet "not a number" of a single.)
                let inf = f32::INFINITY.to_bits() as u64;
                for (r, w) in [(2, 0u64), (3, 0), (9, 0x3ff0_0000_7fc0_0001), (10, 1 << 63), (11, inf)] {
                    (c.xmm[2 * r], c.xmm[2 * r + 1], c.ymm[2 * r], c.ymm[2 * r + 1]) = (w, w, w, w);
                }
            });
            assert!(jit.stats.entered >= 1);
        }
        // An addend from memory is looked at whatever is known of the register
        // written: vaddpd ymm1, ymm2, ymm2; vfmadd213pd ymm1, ymm3, [rsi], of 256
        // bits and of 128.
        for last in [[0xc4u8, 0xe2, 0xe5, 0xa8, 0x0e], [0xc4, 0xe2, 0xe1, 0xa8, 0x0e]] {
            let code = [&[0xc5u8, 0xed, 0x58, 0xca][..], &last, &[0x0f, 0x05]].concat();
            assert_eq!(checks_in(&code, false), 3);
            let quiet = 0x7ff8_0000_0000_0001u64.to_le_bytes().repeat(4);
            let mut jit = Jit::new(false, 1).unwrap();
            let c = both(&mut jit, &mut guest(&code, &quiet), CODE, &|c| {
                let inf = f64::INFINITY.to_bits();
                (c.xmm[6], c.xmm[7], c.ymm[6], c.ymm[7]) = (inf, inf, inf, inf);
                c.reg[RSI] = DATA;
            });
            assert_eq!(c.mxcsr & 1, 0);
            assert!(jit.stats.entered >= 1);
        }
        crate::cpu::HASWELL_HERE.with(|h| h.set(false));
    }

    #[test]
    fn what_a_host_instruction_may_write_of_the_guests_vectors() {
        // (R297.) What the assembler gives for each, and the registers of v0 to v15
        // it writes; more may be said, but not of these.
        use translate::may_write_vector as of;
        let exact = [
            (a64::fp_mem_imm(a64::FpSize::Q, true, 3, 20, 16, true), 1 << 3),
            (a64::fp_mem_imm(a64::FpSize::Q, false, 3, 20, 16, true), 0),
            (a64::fp_mem_imm(a64::FpSize::D, true, 4, 20, 16, true), 1 << 4),
            (a64::fp_mem_imm(a64::FpSize::S, false, 4, 20, 16, true), 0),
            (0x3dc0_0060, 1),                // ldr q0, [x3]
            (0x3cc1_0061, 1 << 1),           // ldur q1, [x3, #16]
            (0x3c81_0061, 0),                // stur q1, [x3, #16]
            (0x3ce5_6862, 1 << 2),           // ldr q2, [x3, x5]
            (0x3ca5_6862, 0),                // str q2, [x3, x5]
            (0xad40_1865, 1 << 5 | 1 << 6),  // ldp q5, q6, [x3]
            (0xad00_1865, 0),                // stp q5, q6, [x3]
            (0x9c00_0047, 1 << 7),           // ldr q7, 8
            (0x9c80_0047, 1 << 7),           // ldr q7, -1048568
            (0x4c40_2068, 0xf << 8),         // ld1 {v8.16b-v11.16b}, [x3]
            (0x4c00_2068, 0),                // st1 {v8.16b-v11.16b}, [x3]
            (0x4ddf_cc69, 0xf << 9),         // ld1r {v9.2d}, [x3], #8
            (0x1dc0_0869, 1 << 9),           // ldapur q9, [x3]
            (0x9e67_006a, 1 << 10),          // fmov d10, x3
            (0x4e18_1c6b, 1 << 11),          // mov v11.d[1], x3
            (0x9e62_006c, 1 << 12),          // scvtf d12, x3
            (a64::fcmp(true, 19, 19), 0),
            (a64::fcmp(false, 2, 2), 0),
            (a64::fccmp(true, 2, 3, 0b0111, a64::Cond::Vc), 0),
            (a64::vfmax(true, 19, 1, 2), 0), // a register of the block's own
            (a64::vfmla(true, false, 13, 1, 2), 1 << 13),
            (a64::vlogic(a64::VLogic::Orr, 15, 1, 1), 1 << 15),
            (0x9100_4063, 0),                // add x3, x3, #16
            (0xf940_0063, 0),                // ldr x3, [x3]
            (0xa940_1063, 0),                // ldp x3, x4, [x3]
            (0xc8df_fc63, 0),                // ldar x3, [x3]
        ];
        for (i, (w, want)) in exact.into_iter().enumerate() {
            assert_eq!(of(w), want, "the {i}th, {w:08x}");
        }
    }

    #[test]
    fn comparisons_of_floats_under_every_condition() {
        // ucomisd, comisd, ucomiss, comiss of xmm1 with xmm2 and with [rsi]; and
        // with XMM8 and XMM9.
        let d = |x: f64| x.to_bits();
        let f = |x: f32| x.to_bits() as u64 | 0x5555 << 32;
        let double: [&[u8]; 5] = [&[0x66, 0x0f, 0x2e, 0xca], &[0x66, 0x0f, 0x2f, 0xca], &[0x66, 0x0f, 0x2e, 0x0e], &[0x66, 0x0f, 0x2f, 0x0e], &[0x66, 0x45, 0x0f, 0x2e, 0xc1]];
        let single: [&[u8]; 5] = [&[0x0f, 0x2e, 0xca], &[0x0f, 0x2f, 0xca], &[0x0f, 0x2e, 0x0e], &[0x0f, 0x2f, 0x0e], &[0x45, 0x0f, 0x2e, 0xc1]];
        let nan = 0x7ff8_0000_0000_0000u64;
        let pairs = [
            (d(1.0), d(2.0)), (d(2.0), d(1.0)), (d(1.5), d(1.5)), (d(0.0), d(-0.0)), (d(-1.0), d(1.0)),
            (d(f64::INFINITY), d(1.0)), (nan, d(1.0)), (d(1.0), nan), (nan, nan), (0x7ff0_0000_0000_0001, d(0.0)),
        ];
        let nan = 0x7fc0_0000u64;
        let small = [
            (f(1.0), f(2.0)), (f(2.0), f(1.0)), (f(1.5), f(1.5)), (f(0.0), f(-0.0)), (f(-1.0), f(1.0)),
            (f(f32::INFINITY), f(1.0)), (nan, f(1.0)), (f(1.0), nan), (nan, nan), (0x7f80_0001, f(0.0)),
        ];
        for (list, pairs) in [(&double, &pairs), (&single, &small)] {
            for &(a, b) in pairs.iter() {
                under_every_condition(&list[..], &b.to_le_bytes(), &|c| {
                    fill_xmm(c);
                    (c.xmm[2], c.xmm[4], c.xmm[16], c.xmm[18]) = (a, b, a, b);
                    c.reg[RSI] = DATA;
                });
            }
        }
        // What each comes to, said outright for a double (2: the jump is taken):
        // above, below, equal, and not numbers (which is below, equal and odd at once).
        for (a, b, ja, jb, je, jp) in [(2.0, 1.0, 2, 1, 1, 1), (1.0, 2.0, 1, 2, 1, 1), (1.0, 1.0, 1, 1, 2, 1), (f64::NAN, 1.0, 1, 2, 2, 2)] {
            for (cc, want) in [(7u8, ja), (2, jb), (4, je), (10, jp)] {
                let code = [&[0x66, 0x0f, 0x2e, 0xca][..], &pick(cc)].concat();
                let (c, _) = checked(&code, &[], &|c| (c.xmm[2], c.xmm[4]) = (d(a), d(b)));
                assert_eq!(c.reg[RDX], want, "{a} and {b}, condition {cc}");
            }
        }
    }

    #[test]
    fn a_comparison_of_floats_read_by_setcc_cmovcc_and_adc() {
        // ucomisd xmm1, xmm2; then setcc dl / cmovcc edx, ebx / adc edx, 0
        let mut list = Vec::new();
        for cc in 0..16u8 {
            list.push(([&[0x66, 0x0f, 0x2e, 0xca][..], &[0x0f, 0x90 | cc, 0xc2]].concat(), 2));
            list.push(([&[0x66, 0x0f, 0x2e, 0xca][..], &[0x0f, 0x40 | cc, 0xd3]].concat(), 2));
        }
        list.push((vec![0x66, 0x0f, 0x2e, 0xca, 0x83, 0xd2, 0x00], 2));
        let pairs = [(1.0f64, 2.0f64), (2.0, 1.0), (1.0, 1.0), (f64::NAN, 1.0), (1.0, f64::NAN)];
        sse(&list, pairs.len(), &|_| Vec::new(), &|case, c| {
            (c.xmm[2], c.xmm[4]) = (pairs[case].0.to_bits(), pairs[case].1.to_bits());
            c.reg[RBX] = 0x77;
            c.reg[RDX] = 0x1100;
        });
    }

    #[test]
    fn the_hosts_flags_are_not_asked_after_arithmetic_of_floats_spent_them() {
        // cmp eax, ebx; <SSE>; then every condition. A move leaves the host's flags as
        // the compare made them, and so does a conversion between doubles and
        // singles (R305); arithmetic, the smaller, and the conversions that test
        // their result do not, and the jump reads the record.
        let list: [&[u8]; 10] = [
            &[0x39, 0xd8, 0xf2, 0x0f, 0x10, 0xca],       // movsd xmm1, xmm2
            &[0x39, 0xd8, 0xf2, 0x0f, 0x58, 0xca],       // addsd xmm1, xmm2
            &[0x39, 0xd8, 0xf2, 0x0f, 0x5d, 0xca],       // minsd xmm1, xmm2
            &[0x39, 0xd8, 0xf2, 0x0f, 0x2c, 0xca],       // cvttsd2si ecx, xmm2
            &[0x39, 0xd8, 0xf2, 0x48, 0x0f, 0x2c, 0xca], // cvttsd2si rcx, xmm2
            &[0x39, 0xd8, 0xf2, 0x0f, 0x5a, 0xca],       // cvtsd2ss xmm1, xmm2
            // And the packed, of 128 bits and (R256, which `--jit-check` found
            // asking the host's flags after) of 256.
            &[0x39, 0xd8, 0x66, 0x0f, 0x58, 0xca], // addpd xmm1, xmm2
            &[0x39, 0xd8, 0xc5, 0xed, 0x58, 0xcb], // vaddpd ymm1, ymm2, ymm3
            &[0x39, 0xd8, 0xc5, 0xfc, 0x51, 0xca], // vsqrtps ymm1, ymm2
            &[0x39, 0xd8, 0xc5, 0xec, 0x5f, 0xcb], // vmaxps ymm1, ymm2, ymm3
        ];
        for (a, b) in [(1u64, 2u64), (2, 1), (5, 5), (0x8000_0000, 1), (0x7fff_ffff, 0xffff_ffff)] {
            under_every_condition(&list, &[], &|c| {
                (c.reg[RAX], c.reg[RBX]) = (a, b);
                (c.xmm[2], c.xmm[4]) = (1.5f64.to_bits(), 2.5f64.to_bits());
            });
        }
        // The jump is in the compare's block after the move and the conversion, and
        // not after the others: it is the interpreter's there, which reads the record.
        for (i, ins) in list.into_iter().enumerate() {
            assert_eq!(shape(&[ins, &pick(2)[..]].concat(), true).0, if i == 0 || i == 5 { 3 } else { 2 }, "{i}");
        }
    }

    #[test]
    fn a_comparison_of_floats_whose_flags_only_a_jump_reads_writes_no_record() {
        // ucomisd xmm1, xmm2; ja over; add edx, 1; over: add edx, 2; syscall
        let code = [0x66, 0x0f, 0x2e, 0xca, 0x77, 0x03, 0x83, 0xc2, 0x01, 0x83, 0xc2, 0x02, 0x0f, 0x05];
        // (MOVZ x21 with the kind of a comparison of doubles.)
        let record = a64::movz(true, 21, (cpu::REC_FLOAT << 8 | 64) as u16, 0);
        let has = |exact| translate(&guest(&code, &[]), CODE, exact).unwrap().words.contains(&record);
        assert!(has(true) && !has(false));
        for (a, b, want) in [(2.0f64, 1.0f64, 2), (1.0, 2.0, 3), (f64::NAN, 1.0, 3)] {
            let (c, _) = checked(&code, &[], &|c| (c.xmm[2], c.xmm[4]) = (a.to_bits(), b.to_bits()));
            assert_eq!(c.reg[RDX], want);
        }
    }

    #[test]
    fn integers_to_floats_and_back() {
        // cvtsi2sd and cvtsi2ss xmm1 from eax, rax, [rsi] of 32 and of 64 bits.
        let mut list = Vec::new();
        for pre in [0xf2u8, 0xf3] {
            list.push((vec![pre, 0x0f, 0x2a, 0xc8], 1));
            list.push((vec![pre, 0x48, 0x0f, 0x2a, 0xc8], 1));
            list.push((vec![pre, 0x0f, 0x2a, 0x0e], 1));
            list.push((vec![pre, 0x48, 0x0f, 0x2a, 0x0e], 1));
        }
        // What is exact, and what must be rounded (to 53 bits, to 24).
        let ints = [0u64, 1, u64::MAX, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff_8000_0000, i64::MAX as u64, 1 << 63, 0x20_0000_0000_0001, 0x20_0000_0000_0003, 16_777_217, 16_777_219, 0x1234_5678_9abc_def0];
        let n = sse(&list, ints.len(), &|case| ints[case].to_le_bytes().to_vec(), &|case, c| {
            fill_xmm(c);
            c.reg[RAX] = ints[case];
            c.reg[RSI] = DATA;
        });
        assert_eq!(n as usize, list.len() * ints.len());

        // cvttsd2si and cvttss2si to eax and to rax, from xmm1 and from [rsi]: every
        // one in its block to the end, what does not fit and what is not a number too.
        for (pre, values) in [(0xf2u8, doubles()), (0xf3, singles())] {
            let list = [
                (vec![pre, 0x0f, 0x2c, 0xc1], 1),
                (vec![pre, 0x48, 0x0f, 0x2c, 0xc1], 1),
                (vec![pre, 0x0f, 0x2c, 0x06], 1),
                (vec![pre, 0x48, 0x0f, 0x2c, 0x06], 1),
                (vec![pre, 0x4c, 0x0f, 0x2c, 0xf9], 1), // to r15
            ];
            let n = sse(&list, values.len(), &|case| values[case].to_le_bytes().to_vec(), &|case, c| {
                c.xmm[2] = values[case];
                c.reg[RAX] = 0x1111_2222_3333_4444;
                c.reg[RSI] = DATA;
            });
            // Every case by a block, but the two forms of 32 bits where the value is
            // not a number or is 2^31 - 1 or more: those are left to the interpreter,
            // which says whether the conversion is invalid (R116).
            let left = values
                .iter()
                .filter(|&&v| {
                    let x = if pre == 0xf2 { f64::from_bits(v) } else { f32::from_bits(v as u32) as f64 };
                    x.is_nan() || x >= 2147483647.0
                })
                .count();
            assert_eq!(n as usize, list.len() * values.len() - 2 * left);
        }
        // Said outright: what x86 gives where the host would give something else.
        for (v, want32, want64) in [
            (3e9f64, 0x8000_0000u64, 3_000_000_000u64),
            (-3e9, 0x8000_0000, -3_000_000_000i64 as u64),
            (1e19, 0x8000_0000, 1 << 63),
            (f64::NAN, 0x8000_0000, 1 << 63),
            (2147483647.5, 0x7fff_ffff, 0x7fff_ffff),
            (-1.9, 0xffff_ffff, u64::MAX),
        ] {
            // cvttsd2si eax, xmm1; cvttsd2si rbx, xmm1; syscall
            let (c, _) = checked(&[0xf2, 0x0f, 0x2c, 0xc1, 0xf2, 0x48, 0x0f, 0x2c, 0xd9, 0x0f, 0x05], &[], &|c| {
                c.xmm[2] = v.to_bits();
                c.reg[RAX] = u64::MAX;
            });
            assert_eq!((c.reg[RAX], c.reg[RBX]), (want32, want64), "{v}");
        }
    }

    #[test]
    fn between_singles_and_doubles() {
        // cvtsd2ss and cvtss2sd xmm1 from xmm2 and from [rsi].
        for (pre, values) in [(0xf2u8, doubles()), (0xf3, singles())] {
            let list = [(vec![pre, 0x0f, 0x5a, 0xca], 1), (vec![pre, 0x0f, 0x5a, 0x0e], 1), (vec![pre, 0x45, 0x0f, 0x5a, 0xf8], 1)];
            sse(&list, values.len(), &|case| values[case].to_le_bytes().to_vec(), &|case, c| {
                fill_xmm(c);
                (c.xmm[4], c.xmm[16]) = (values[case], values[case]);
                c.reg[RSI] = DATA;
            });
        }
    }

    #[test]
    fn moves_and_logic_of_the_xmm_registers() {
        let list: Vec<(Vec<u8>, usize)> = [
            // movsd and movss: register to register (the rest kept), from memory (the
            // rest zero), to memory; by both opcodes.
            &[0xf2u8, 0x0f, 0x10, 0xca][..], &[0xf2, 0x0f, 0x10, 0x0e], &[0xf2, 0x0f, 0x11, 0x0e], &[0xf2, 0x0f, 0x11, 0xca],
            &[0xf3, 0x0f, 0x10, 0xca], &[0xf3, 0x0f, 0x10, 0x0e], &[0xf3, 0x0f, 0x11, 0x0e], &[0xf3, 0x0f, 0x11, 0xca],
            // movups, movupd, movaps, movapd, movdqa, movdqu: each way.
            &[0x0f, 0x10, 0xca], &[0x0f, 0x10, 0x0e], &[0x0f, 0x11, 0x0e], &[0x0f, 0x11, 0xca],
            &[0x66, 0x0f, 0x10, 0x0e], &[0x66, 0x0f, 0x11, 0x0e],
            &[0x0f, 0x28, 0xca], &[0x0f, 0x28, 0x0e], &[0x0f, 0x29, 0x0e], &[0x66, 0x0f, 0x28, 0xca], &[0x66, 0x0f, 0x29, 0xca],
            &[0x66, 0x0f, 0x6f, 0xca], &[0x66, 0x0f, 0x6f, 0x0e], &[0x66, 0x0f, 0x7f, 0x0e], &[0x66, 0x0f, 0x7f, 0xca],
            &[0xf3, 0x0f, 0x6f, 0x0e], &[0xf3, 0x0f, 0x7f, 0x0e], &[0xf3, 0x0f, 0x6f, 0xca],
            // movd and movq with a general register and with memory.
            &[0x66, 0x0f, 0x6e, 0xc8], &[0x66, 0x48, 0x0f, 0x6e, 0xc8], &[0x66, 0x0f, 0x6e, 0x0e], &[0x66, 0x48, 0x0f, 0x6e, 0x0e],
            &[0x66, 0x0f, 0x7e, 0xc8], &[0x66, 0x48, 0x0f, 0x7e, 0xc8], &[0x66, 0x0f, 0x7e, 0x0e], &[0x66, 0x48, 0x0f, 0x7e, 0x0e],
            // movq between XMM registers and memory, by both opcodes.
            &[0xf3, 0x0f, 0x7e, 0xca], &[0xf3, 0x0f, 0x7e, 0x0e], &[0x66, 0x0f, 0xd6, 0xca], &[0x66, 0x0f, 0xd6, 0x0e],
            // and, andn, or, xor: of singles, of doubles, of integers; from memory; of
            // a register with itself.
            &[0x0f, 0x54, 0xca], &[0x0f, 0x55, 0xca], &[0x0f, 0x56, 0xca], &[0x0f, 0x57, 0xca],
            &[0x66, 0x0f, 0x54, 0xca], &[0x66, 0x0f, 0x55, 0xca], &[0x66, 0x0f, 0x56, 0xca], &[0x66, 0x0f, 0x57, 0xca],
            &[0x66, 0x0f, 0xdb, 0xca], &[0x66, 0x0f, 0xdf, 0xca], &[0x66, 0x0f, 0xeb, 0xca], &[0x66, 0x0f, 0xef, 0xca],
            &[0x0f, 0x54, 0x0e], &[0x0f, 0x55, 0x0e], &[0x66, 0x0f, 0xdf, 0x0e], &[0x66, 0x0f, 0xef, 0x0e],
            &[0x0f, 0x57, 0xc9], &[0x0f, 0x55, 0xc9], &[0x66, 0x0f, 0xef, 0xc9],
            // Into the upper half: movlhps xmm1, xmm2; movhps and movhpd xmm1, [rsi].
            &[0x0f, 0x16, 0xca], &[0x0f, 0x16, 0x0e], &[0x66, 0x0f, 0x16, 0x0e], &[0x45, 0x0f, 0x16, 0xc1],
            // The upper eight: xorps xmm8, xmm9; addsd xmm8, xmm9; movsd xmm15, [rsi];
            // movaps xmm9, xmm1; movq r9, xmm10; movd xmm11, r9d; movsd [rsi + 8], xmm14
            &[0x45, 0x0f, 0x57, 0xc1], &[0xf2, 0x45, 0x0f, 0x58, 0xc1], &[0xf2, 0x44, 0x0f, 0x10, 0x3e],
            &[0x44, 0x0f, 0x28, 0xc9], &[0x66, 0x4d, 0x0f, 0x7e, 0xd1], &[0x66, 0x45, 0x0f, 0x6e, 0xd9],
            &[0xf2, 0x44, 0x0f, 0x11, 0x76, 0x08],
            // With an address that is worked out: movsd xmm1, [rsi + rax*8 + 16];
            // movups [rsi + rax + 5], xmm2
            &[0xf2, 0x0f, 0x10, 0x4c, 0xc6, 0x10], &[0x0f, 0x11, 0x54, 0x06, 0x05],
        ]
        .iter()
        .map(|i| (i.to_vec(), 1))
        .collect();
        let data: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37) ^ 0xa5).collect();
        let n = sse(&list, 2, &|_| data.clone(), &|case, c| {
            fill_xmm(c);
            c.reg[RAX] = if case == 0 { 2 } else { 0x1234_5678_9abc_def0 & 3 };
            c.reg[RSI] = DATA;
            c.reg[9] = 0xfedc_ba98_7654_3210;
        });
        // (Ordered, an access of 16 bytes that is not aligned and crosses a line of
        // 16 is refused by the host and made by the interpreter: one of these, the
        // first time. The second time its block is made with the access plain: R271.)
        let ordered = std::env::var_os("R64M_ORDERED").is_some();
        assert_eq!(n as usize, list.len() * 2 - if ordered { 1 } else { 0 });
        // Said outright, one of each kind: movsd from a register keeps the upper half
        // and from memory clears it; movd clears all above 32 bits.
        let (c, _) = checked(&[0xf2, 0x0f, 0x10, 0xca, 0xf2, 0x0f, 0x10, 0x1e, 0x66, 0x0f, 0x6e, 0xe0, 0x0f, 0x05], &9u64.to_le_bytes(), &|c| {
            fill_xmm(c);
            (c.xmm[2], c.xmm[3], c.xmm[4]) = (1, 2, 3);
            c.reg[RAX] = 0x1_0000_0005;
            c.reg[RSI] = DATA;
        });
        assert_eq!((c.xmm[2], c.xmm[3], c.xmm[6], c.xmm[7], c.xmm[8], c.xmm[9]), (3, 2, 9, 0, 5, 0));
    }

    #[test]
    fn every_block_refused_at_an_instruction_is_made_again() {
        // (R286.) mov ecx, 5; again: movups [rsi], xmm1; add rax, 1; sub ecx, 1;
        // jne again; syscall. Run once with the store at a multiple of 16: two
        // blocks hold it, the one from the top and the one from `again`, and
        // neither is refused. Then from the top with the store across a line of
        // 16 bytes: the first block is refused at it and made again; the block
        // from `again` is refused at it once, in the second turn, and made again
        // too. Before, it was kept and refused in every turn after the first.
        let code = [0xb9, 0x05, 0x00, 0x00, 0x00, 0x0f, 0x11, 0x0e, 0x48, 0x83, 0xc0, 0x01, 0x83, 0xe9, 0x01, 0x75, 0xf4, 0x0f, 0x05];
        let data = [0u8; 256];
        let run = |ordered: bool| {
            let mut m = guest(&code, &data);
            let mut jit = Jit::new(false, 1).unwrap();
            jit.ordered = ordered;
            let mut c = Cpu::new(CODE, DATA + 2048);
            fill_xmm(&mut c);
            c.reg[RSI] = DATA + 32;
            let Event::Syscall = jit.run(&mut c, &mut m) else { panic!("it stopped") };
            let before = (jit.stats.faults, jit.stats.refused);
            (c.rip, c.reg[RSI]) = (CODE, DATA + 9);
            let Event::Syscall = jit.run(&mut c, &mut m) else { panic!("it stopped") };
            // And a third time: nothing is refused any more.
            c.rip = CODE;
            let Event::Syscall = jit.run(&mut c, &mut m) else { panic!("it stopped") };
            let mut mem = vec![0u8; 256];
            m.read_bytes(DATA, &mut mem).unwrap();
            (c.reg[RAX], c.steps, mem, before, (jit.stats.faults, jit.stats.refused))
        };
        let (plain, ordered) = (run(false), run(true));
        assert_eq!((plain.0, plain.1, &plain.2), (ordered.0, ordered.1, &ordered.2));
        assert_eq!((plain.3, plain.4), ((0, 0), (0, 0)));
        // Two faults, of one instruction: one for each block that held it.
        assert_eq!((ordered.3, ordered.4), ((0, 0), (2, 1)));
    }

    #[test]
    fn an_access_the_host_refused_for_its_alignment_is_made_plain_the_next_time() {
        // (R271.) Ordered, each of these is at an address that is no multiple of its
        // size and goes across a line of 16 bytes:
        //   mov ecx, 3
        // again:
        //   movups [rsi], xmm1; movups xmm2, [rsi]
        //   mov [rdi], rax; add rax, [rdi]; mov [rbx], edx
        //   push rax; pop r8
        //   vmovups [rsi + 32], ymm1; vmovups ymm3, [rsi + 32]
        //   sub ecx, 1; jne again; syscall
        let code = [
            0xb9, 0x03, 0x00, 0x00, 0x00, 0x0f, 0x11, 0x0e, 0x0f, 0x10, 0x16, 0x48, 0x89, 0x07, 0x48, 0x03, 0x07, 0x89, 0x13, 0x50, 0x41, 0x58, 0xc5, 0xfc, 0x11,
            0x4e, 0x20, 0xc5, 0xfc, 0x10, 0x5e, 0x20, 0x83, 0xe9, 0x01, 0x75, 0xe0, 0x0f, 0x05,
        ];
        let data: Vec<u8> = (0..=255u8).map(|i| i.wrapping_mul(29) ^ 0x5a).collect();
        let run = |ordered: bool| {
            let mut m = guest(&code, &data);
            let mut jit = Jit::new(false, 1).unwrap();
            jit.ordered = ordered;
            let mut c = Cpu::new(CODE, DATA + 2048 + 4);
            fill_xmm(&mut c);
            for (i, y) in c.ymm.iter_mut().enumerate() {
                *y = 0x0123_4567_89ab_cdef ^ (i as u64) << 20;
            }
            (c.reg[RAX], c.reg[RDX]) = (0x1122_3344_5566_7788, 0xcafe_f00d);
            (c.reg[RSI], c.reg[crate::cpu::RDI], c.reg[RBX]) = (DATA + 9, DATA + 64 + 12, DATA + 128 + 14);
            let Event::Syscall = jit.run(&mut c, &mut m) else { panic!("it stopped") };
            // Once more from the top: the block that begins there was the first to
            // be refused, and was dropped for it.
            c.rip = CODE;
            let Event::Syscall = jit.run(&mut c, &mut m) else { panic!("it stopped") };
            let mut mem = vec![0u8; 4096];
            m.read_bytes(DATA, &mut mem).unwrap();
            (c.reg, c.xmm, c.ymm, c.rip, c.steps, mem, jit.stats.faults, jit.stats.refused)
        };
        let (plain, ordered) = (run(false), run(true));
        assert_eq!((plain.0, plain.1, plain.2, plain.3, plain.4), (ordered.0, ordered.1, ordered.2, ordered.3, ordered.4));
        assert!(plain.5 == ordered.5, "memory differs");
        // Each of the nine was refused once, in the first turn, and never again:
        // not in the later turns, nor when the first block is come to again.
        assert_eq!((plain.6, plain.7), (0, 0));
        assert_eq!((ordered.6, ordered.7), (9, 9));
        // What the translator makes of them: no ordered access left in a refused
        // instruction, a barrier for each access; the others as they were.
        let m = guest(&code, &data);
        let all: translate::Refused = [5u64, 8, 11, 14, 17, 19, 20, 22, 27].iter().map(|at| CODE + at).collect();
        let none = translate::translate_with(&m, CODE, false, true, &Default::default(), &Default::default(), &mut Default::default()).unwrap();
        let made = translate::translate_with(&m, CODE, false, true, &all, &Default::default(), &mut Default::default()).unwrap();
        let ordered_in = |b: &translate::Built, i: usize| {
            let end = b.starts.get(i + 1).map_or(b.words.len(), |s| s.0 as usize);
            let words = &b.words[b.starts[i].0 as usize..end];
            (words.iter().filter(|&&w| a64::ordered_size(w).is_some()).count(), words.iter().filter(|&&w| w == a64::DMB_ISH).count(), words.to_vec())
        };
        // (movups: one access; the 8 and 4 bytes and the stack: one; 32 bytes: two.)
        for (i, barriers) in [(1, 1), (2, 1), (3, 1), (4, 1), (5, 1), (6, 1), (7, 1), (8, 2), (9, 2)] {
            assert!(ordered_in(&none, i).0 >= 1 && ordered_in(&none, i).1 == 0, "instruction {i} unrefused");
            assert_eq!((ordered_in(&made, i).0, ordered_in(&made, i).1), (0, barriers), "instruction {i}");
        }
        for i in [0, 10] {
            assert_eq!(ordered_in(&none, i).2, ordered_in(&made, i).2, "instruction {i} is not changed");
        }
        // The barrier is before a store and after a load. (Bit 22 of the host's
        // loads and stores of every kind used here says "load".)
        let access = |w: u32| (w & 0x3b00_0000 == 0x3800_0000).then_some(w >> 22 & 1 == 1);
        for (i, load) in [(1, false), (2, true), (3, false), (4, true), (5, false), (6, false), (7, true), (8, false), (9, true)] {
            let words = ordered_in(&made, i).2;
            for k in (0..words.len()).filter(|&k| words[k] == a64::DMB_ISH) {
                let beside = if load { words[k - 1] } else { words[k + 1] };
                assert_eq!(access(beside), Some(load), "instruction {i}: {words:08x?}");
            }
        }
        // Only what is named: one of them refused, the others are ordered still.
        let one: translate::Refused = [CODE + 11].into_iter().collect();
        let made = translate::translate_with(&m, CODE, false, true, &one, &Default::default(), &mut Default::default()).unwrap();
        for i in 1..=9 {
            assert_eq!(ordered_in(&made, i).0 == 0, i == 3, "instruction {i}");
        }
        // Not in a block that is not ordered.
        let made = translate::translate_with(&m, CODE, false, false, &all, &Default::default(), &mut Default::default()).unwrap();
        assert!(!made.words.contains(&a64::DMB_ISH));
    }

    #[test]
    fn a_fault_at_an_sse_instructions_load_or_store_changes_nothing() {
        // add edx, 1; addsd xmm1, [rsi]; ...  and  add edx, 1; movups [rsi], xmm1
        for (code, access) in [
            (&[0x83u8, 0xc2, 0x01, 0xf2, 0x0f, 0x58, 0x0e, 0x0f, 0x05][..], Access::Read),
            (&[0x83, 0xc2, 0x01, 0x0f, 0x11, 0x0e, 0x0f, 0x05], Access::Write),
        ] {
            let mut m = guest(code, &[]);
            let mut jit = Jit::new(false, 1).unwrap();
            let mut c = Cpu::new(CODE, DATA + 4096);
            fill_xmm(&mut c);
            let xmm = c.xmm;
            c.reg[RSI] = 0x90_0000;
            let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
            assert_eq!(stop, Stop::Fault(crate::mem::Fault::at(0x90_0000, access)));
            assert_eq!((c.rip, c.steps, c.reg[RDX], c.xmm), (CODE + 3, 1, 1, xmm));
            assert_eq!(jit.stats.faults, 1);
        }
    }
    #[test]
    fn a_block_without_sse_made_first_goes_on_to_one_with() {
        // again: add edx, 1; jmp on; on: addsd xmm1, xmm2; sub ebx, 1; jne again; syscall
        // The way in is through the first block, which does not use the XMM registers,
        // and they are not loaded there; the second loads them when it is first come
        // to, and not again while the loop goes round in generated code.
        let code = [0x83, 0xc2, 0x01, 0xeb, 0x00, 0xf2, 0x0f, 0x58, 0xca, 0x83, 0xeb, 0x01, 0x75, 0xf2, 0x0f, 0x05];
        let (c, _) = checked(&code, &[], &|c| {
            (c.xmm[2], c.xmm[3], c.xmm[4]) = (1.0f64.to_bits(), 9, 0.5f64.to_bits());
            c.reg[RBX] = 1000;
        });
        assert_eq!((c.xmm[2], c.xmm[3], c.reg[RDX]), (501.0f64.to_bits(), 9, 1000));
        // A block with no SSE in it does not begin with the loading, and one with
        // does, after its look: where its second way in is (R225).
        let begins = |code: &[u8]| translate(&guest(code, &[]), CODE, false).unwrap().words[1];
        let loading = a64::mem_imm(a64::Size::X, a64::Mem::Load, 16, 31, crate::jit::XMM_LOADED);
        assert_ne!(begins(&[0x83, 0xc2, 0x01, 0x0f, 0x05]), loading);
        assert_eq!(begins(&[0xf2, 0x0f, 0x58, 0xca, 0x0f, 0x05]), loading);
    }
    #[test]
    fn packed_integers_element_by_element() {
        // PUNPCKL and PUNPCKH of each size, PCMPGT and PCMPEQ, PADD and PSUB,
        // PMULUDQ: xmm1 with xmm2, with [rsi], with itself, and xmm9 with xmm10.
        let mut list = Vec::new();
        for op in [0x60u8, 0x61, 0x62, 0x6c, 0x68, 0x69, 0x6a, 0x6d, 0x64, 0x65, 0x66, 0x74, 0x75, 0x76, 0xfc, 0xfd, 0xfe, 0xd4, 0xf8, 0xf9, 0xfa, 0xfb, 0xf4] {
            list.push((vec![0x66, 0x0f, op, 0xca], 1));
            list.push((vec![0x66, 0x0f, op, 0x0e], 1));
            list.push((vec![0x66, 0x0f, op, 0xc9], 1));
            list.push((vec![0x66, 0x45, 0x0f, op, 0xca], 1));
        }
        // Elements that are equal, that differ in their sign, that carry from one
        // element into where the next would be, and whose products need 64 bits.
        let values: [[u64; 2]; 6] = [
            [0x0102_0304_0506_0708, 0x090a_0b0c_0d0e_0f10],
            [0xffff_ffff_ffff_ffff, 0x8000_0000_7fff_ffff],
            [0x7f80_ff01_8000_7fff, 0x0000_0001_ffff_fffe],
            [0, 0x8080_8080_8080_8080],
            [0x0102_0304_0506_0708, 0x8000_0000_7fff_ffff],
            [0xffff_ffff_0000_0001, 0xdead_beef_cafe_f00d],
        ];
        let n = values.len();
        let checked = sse(&list, n * n, &|case| [values[case % n][0].to_le_bytes(), values[case % n][1].to_le_bytes()].concat(), &|case, c| {
            fill_xmm(c);
            (c.xmm[2], c.xmm[3]) = (values[case / n][0], values[case / n][1]);
            (c.xmm[4], c.xmm[5]) = (values[case % n][0], values[case % n][1]);
            (c.xmm[18], c.xmm[19]) = (values[case / n][0], values[case / n][1]);
            (c.xmm[20], c.xmm[21]) = (values[case % n][0], values[case % n][1]);
            c.reg[RSI] = DATA;
        });
        assert_eq!(checked as usize, list.len() * n * n);
        // Said outright: punpckldq, pmuludq and pcmpgtd of 32-bit elements 1, 2, 3, 4
        // with 5, 6, 0x80000007, 8.
        for (op, lo, hi) in [
            (0x62u8, 0x0000_0005_0000_0001u64, 0x0000_0006_0000_0002u64),
            (0xf4, 5, 3 * 0x8000_0007),
            (0x66, 0, 0x0000_0000_ffff_ffff),
        ] {
            let (c, _) = checked_run(&[0x66, 0x0f, op, 0xca, 0x0f, 0x05], &|c| {
                (c.xmm[2], c.xmm[3]) = (0x0000_0002_0000_0001, 0x0000_0004_0000_0003);
                (c.xmm[4], c.xmm[5]) = (0x0000_0006_0000_0005, 0x0000_0008_8000_0007);
            });
            assert_eq!((c.xmm[2], c.xmm[3]), (lo, hi), "opcode {op:#x}");
        }
    }

    /// `checked` with no data.
    fn checked_run(code: &[u8], set: &dyn Fn(&mut Cpu)) -> (Cpu, Mem) {
        checked(code, &[], set)
    }

    #[test]
    fn shuffles_by_every_constant() {
        // pshufd xmm1, xmm2 / xmm1, xmm1 / xmm1, [rsi] and shufps the same, with each
        // of the 256 constants.
        let mut list = Vec::new();
        for imm in 0..=255u8 {
            list.push((vec![0x66, 0x0f, 0x70, 0xca, imm], 1));
            list.push((vec![0x66, 0x0f, 0x70, 0xc9, imm], 1));
            list.push((vec![0x66, 0x0f, 0x70, 0x0e, imm], 1));
            list.push((vec![0x0f, 0xc6, 0xca, imm], 1));
            list.push((vec![0x0f, 0xc6, 0xc9, imm], 1));
            list.push((vec![0x0f, 0xc6, 0x0e, imm], 1));
        }
        let data: Vec<u8> = (0..16u8).map(|i| 0xa0 + i).collect();
        let n = sse(&list, 1, &|_| data.clone(), &|_, c| {
            fill_xmm(c);
            (c.xmm[2], c.xmm[3]) = (0x1111_1111_0000_0000, 0x3333_3333_2222_2222);
            (c.xmm[4], c.xmm[5]) = (0x5555_5555_4444_4444, 0x7777_7777_6666_6666);
            c.reg[RSI] = DATA;
        });
        assert_eq!(n as usize, list.len());
        // Said outright: pshufd by 1Bh turns the four end for end; shufps by DDh is
        // the odd elements of the register and then of the operand.
        let (c, _) = checked_run(&[0x66, 0x0f, 0x70, 0xda, 0x1b, 0x0f, 0xc6, 0xca, 0xdd, 0x0f, 0x05], &|c| {
            (c.xmm[2], c.xmm[3]) = (0x1111_1111_0000_0000, 0x3333_3333_2222_2222);
            (c.xmm[4], c.xmm[5]) = (0x5555_5555_4444_4444, 0x7777_7777_6666_6666);
        });
        assert_eq!((c.xmm[6], c.xmm[7]), (0x6666_6666_7777_7777, 0x4444_4444_5555_5555));
        assert_eq!((c.xmm[2], c.xmm[3]), (0x3333_3333_1111_1111, 0x7777_7777_5555_5555));
    }

    #[test]
    fn packed_shifts_by_every_count() {
        // psrlw, psraw, psllw; psrld, psrad, pslld; psrlq, psllq: of xmm1 and of
        // xmm9, by nothing, by less than the width, by the width, and by more.
        let mut list = Vec::new();
        // And of the whole register by bytes: psrldq and pslldq.
        for (op, fields) in [(0x71u8, &[2u8, 4, 6][..]), (0x72, &[2, 4, 6]), (0x73, &[2, 3, 6, 7])] {
            for &field in fields {
                for by in [0u8, 1, 7, 8, 15, 16, 17, 24, 31, 32, 33, 63, 64, 65, 128, 255] {
                    list.push((vec![0x66, 0x0f, op, 0xc1 | field << 3, by], 1));
                    list.push((vec![0x66, 0x41, 0x0f, op, 0xc1 | field << 3, by], 1));
                }
            }
        }
        let values: [[u64; 2]; 3] = [[0x8001_7fff_8000_0001, 0xffff_ffff_0000_0001], [0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210], [u64::MAX, 1 << 63]];
        let n = sse(&list, values.len(), &|_| Vec::new(), &|case, c| {
            fill_xmm(c);
            (c.xmm[2], c.xmm[3], c.xmm[18], c.xmm[19]) = (values[case][0], values[case][1], values[case][1], values[case][0]);
        });
        assert_eq!(n as usize, list.len() * values.len());
        // What is not read: a shift of memory, and a shift of 64 bits with its sign.
        for code in [&[0x66u8, 0x0f, 0x72, 0x16, 1][..], &[0x66, 0x0f, 0x73, 0xe1, 1]] {
            assert!(translate(&guest(code, &[]), CODE, true).is_none(), "{code:02x?}");
        }
        // Nor the instructions of the MMX registers, which these opcodes are without
        // 66h (PSHUFW among them; PSHUFHW and PSHUFLW are read since R274).
        for code in [&[0x0fu8, 0xfe, 0xca][..], &[0x0f, 0x72, 0xd1, 1], &[0x0f, 0x70, 0xca, 0]] {
            assert!(translate(&guest(code, &[]), CODE, true).is_none(), "{code:02x?}");
        }
    }
    #[test]
    fn code_the_guest_may_not_write_is_not_guarded() {
        // The same loop as "a store to data beside code", with its code on a page
        // the guest may only read and run, as a compiled program's is (ADR 0016): the
        // data two of the guest's pages on is in the same host page where those are
        // 16 KB, and every store goes straight to it.
        // again: add [rsi], ebx; add edx, [rsi]; sub ebx, 1; jne again; syscall
        let code = [0x01, 0x1e, 0x03, 0x16, 0x83, 0xeb, 0x01, 0x75, 0xf7, 0x0f, 0x05];
        let rounds = 300u64;
        for check in [true, false] {
            let mut m = guest(&code, &[]);
            m.map(CODE + 0x2000, 4096, R | W).unwrap();
            let mut jit = Jit::new(check, 1).unwrap();
            let c = both(&mut jit, &mut m, CODE, &|c| {
                c.reg[RBX] = rounds;
                c.reg[RSI] = CODE + 0x2000;
            });
            let total: u64 = (1..=rounds).map(|k| (k..=rounds).sum::<u64>()).sum();
            assert_eq!(c.reg[RDX], total & 0xffff_ffff);
            assert!(jit.stats.blocks >= 1 && !m.is_code(CODE) && jit.holds.is_empty());
            assert_eq!((jit.stats.beside, jit.stats.faults, jit.stats.forgotten), (0, 0, 0));
        }
        // And a block that rests on code it only read (to leave a record of the flags
        // out) is guarded if that is on a page the guest may write, though its own
        // instructions are not: add eax, ebx at a page's end, cmp eax, ecx on the next.
        let mut m = Mem::reserve().unwrap();
        m.map(CODE, 4096, R | W).unwrap();
        m.write_bytes(CODE + 4094, &[0x01, 0xd8]).unwrap();
        m.protect(CODE, 4096, R | X).unwrap();
        m.map(CODE + 4096, 4096, R | W | X).unwrap();
        m.write_bytes(CODE + 4096, &[0x39, 0xc8, 0x0f, 0x05]).unwrap();
        m.map(DATA, 4096, R | W).unwrap();
        let mut jit = Jit::new(false, 1).unwrap();
        both(&mut jit, &mut m, CODE + 4094, &|c| c.reg[RBX] = 1);
        assert!(m.is_code(CODE + 4096) && jit.holds.len() == 2);
    }
    #[test]
    fn a_rotation_at_a_blocks_end_is_checked_as_the_interpreter_has_it() {
        // 63 times mov eax, eax; then ror edi, 9 as the 64th instruction, which is the
        // most a block holds; then add edx, ebx, which writes the flags the rotation
        // changed, and syscall. With every block checked the rotation's flags are
        // compared at its block's end, so it may not be in that block; without, it is,
        // and nothing reads them.
        let mut code = [0x89u8, 0xc0].repeat(63);
        code.extend([0xc1, 0xcf, 0x09, 0x01, 0xda, 0x0f, 0x05]);
        let (c, _) = checked(&code, &[], &|c| {
            c.reg[crate::cpu::RDI] = 0x8000_0101;
            c.reg[RBX] = 1;
        });
        assert_eq!((c.reg[crate::cpu::RDI], c.reg[RDX], c.steps), (0x80c0_0000, 1, 66));
        // (Since R284 it is in the block either way: its carry is said beside the
        // record, and the check compares it.)
        assert_eq!((shape(&code, true).0, shape(&code, false).0), (64, 64));
    }
    #[test]
    fn operands_relative_to_fs_and_gs() {
        // What a function compiled with the stack protector does: mov rax, fs:[28h];
        // sub rax, fs:[28h]. And: mov fs:[rsi + 8], rbx; add eax, gs:[rbx*4 + 10h];
        // movsd xmm1, fs:[30h]; lea rax, fs:[rsi + 8], which is the address without
        // the segment.
        let list = [
            (vec![0x64, 0x48, 0x8b, 0x04, 0x25, 0x28, 0, 0, 0], 1),
            (vec![0x64, 0x48, 0x2b, 0x04, 0x25, 0x28, 0, 0, 0], 1),
            (vec![0x64, 0x48, 0x8b, 0x04, 0x25, 0x28, 0, 0, 0, 0x64, 0x48, 0x2b, 0x04, 0x25, 0x28, 0, 0, 0, 0x75, 0x02, 0x89, 0xc2], 3),
            (vec![0x64, 0x48, 0x89, 0x5e, 0x08], 1),
            (vec![0x65, 0x03, 0x04, 0x9d, 0x10, 0, 0, 0], 1),
            (vec![0xf2, 0x64, 0x0f, 0x10, 0x0c, 0x25, 0x30, 0, 0, 0], 1),
            (vec![0x64, 0x48, 0x8d, 0x46, 0x08], 1),
        ];
        let data: Vec<u8> = (0..=255u8).collect();
        let n = sse(&list, 2, &|_| data.clone(), &|case, c| {
            fill_xmm(c);
            c.fs_base = DATA + 0x40 + 8 * case as u64;
            c.gs_base = DATA + 0x80;
            (c.reg[RAX], c.reg[RBX], c.reg[RSI]) = (0x1111_2222_3333_4444, 3, 0x20);
        });
        // (One of them is two blocks where each is checked: it has a jump.)
        assert_eq!(n as usize, (list.len() + 1) * 2);
        // Said outright: the word at FS + 28h, and LEA's answer.
        let (c, m) = checked(&[0x64, 0x48, 0x8b, 0x04, 0x25, 0x28, 0, 0, 0, 0x64, 0x48, 0x8d, 0x5e, 0x08, 0x0f, 0x05], &data, &|c| {
            c.fs_base = DATA + 0x40;
            c.reg[RSI] = 0x20;
        });
        assert_eq!((c.reg[RAX], c.reg[RBX]), (m.read_u64(DATA + 0x68).unwrap(), 0x28));
    }

    #[test]
    fn bit_tests_where_only_the_carry_is_asked_for() {
        // bt, bts, btr, btc of EAX and of RAX, by EBX/RBX and by a constant.
        let mut tests: Vec<Vec<u8>> = Vec::new();
        for rex in [&[][..], &[0x48][..]] {
            for op in [0xa3u8, 0xab, 0xb3, 0xbb] {
                tests.push([rex, &[0x0f, op, 0xd8]].concat());
            }
            for field in 4..8u8 {
                for n in [0u8, 5, 31, 32, 63, 200] {
                    tests.push([rex, &[0x0f, 0xba, 0xc0 | field << 3, n]].concat());
                }
            }
        }
        let values = [(0u64, 0u64), (u64::MAX, 5), (0x8000_0000_0000_0020, 5), (0x8000_0000_0000_0020, 63), (0x1_0000_0000, 32), (0xffff_fffe, 64), (0x20, 0xffff_ff05), (1 << 31, 31)];
        let set = |case: usize, c: &mut Cpu| {
            (c.reg[RAX], c.reg[RBX]) = values[case];
            c.reg[RDX] = 0x100;
            // Flags that a bit test leaves and the instruction after writes over.
            c.rflags |= 0x8c4;
        };
        // Read by setc and by adc, then all written over: in one block, checked.
        let mut list = Vec::new();
        for t in &tests {
            list.push(([&t[..], &[0x0f, 0x92, 0xc1, 0x83, 0xc2, 0x05]].concat(), 3));
            list.push(([&t[..], &[0x83, 0xd2, 0x00]].concat(), 2));
        }
        let n = sse(&list, values.len(), &|_| Vec::new(), &set);
        assert_eq!(n as usize, list.len() * values.len());
        // Read by a jump on the carry, with both ways writing the flags over: jc
        // over; add edx, 1; over: add edx, 2. The block goes on past the jump, which
        // a checked block does not: held to the interpreter by the whole run.
        for t in &tests {
            let code = [&t[..], &[0x72, 0x03, 0x83, 0xc2, 0x01, 0x83, 0xc2, 0x02, 0x0f, 0x05]].concat();
            assert_eq!(shape(&code, false).0, 4, "{t:02x?}");
            let mut m = guest(&code, &[]);
            let mut jit = Jit::new(false, 1).unwrap();
            for case in 0..values.len() {
                both(&mut jit, &mut m, CODE, &|c| set(case, c));
            }
            assert_eq!(jit.stats.in_blocks as usize, values.iter().map(|&(a, b)| if carry_of(t, a, b) { 3 } else { 4 }).sum::<usize>());
        }
        // Where the other flags are read after it (every condition, and nothing
        // writes them again), the record says that the carry was given since: of
        // the flags as they stood, and of a comparison's before it (cmp ecx, edx).
        let alone: Vec<&[u8]> = tests.iter().step_by(5).map(|t| &t[..]).collect();
        let after: Vec<Vec<u8>> = tests.iter().step_by(5).map(|t| [&[0x39, 0xd1][..], t].concat()).collect();
        let after: Vec<&[u8]> = after.iter().map(|t| &t[..]).collect();
        for &(a, b) in &values[..4] {
            for (i, list) in [&alone, &after].into_iter().enumerate() {
                for (x, y) in [(1u64, 2u64), (2, 1), (5, 5), (0x8000_0000, 1)] {
                    under_every_condition(list, &[], &|c| {
                        (c.reg[RAX], c.reg[RBX], c.reg[crate::cpu::RCX], c.reg[RDX]) = (a, b, x, y);
                        c.rflags |= 0x8c4;
                    });
                }
                // And it is in a block, with the compare if there is one.
                for t in list.iter() {
                    assert_eq!(shape(&[t, &pick(4)[..]].concat(), true).0, 1 + i, "{t:02x?}");
                }
            }
        }
        // Not read: of memory by a register, of memory where the bit is changed,
        // and the rest of the group.
        for code in [&[0x0fu8, 0xa3, 0x1e][..], &[0x0f, 0xba, 0x2e, 1], &[0x0f, 0xba, 0x36, 1], &[0x0f, 0xba, 0x3e, 1], &[0x66, 0x0f, 0xba, 0x26, 1], &[0x0f, 0xba, 0xc0, 1]] {
            assert!(translate(&guest(code, &[]), CODE, false).is_none(), "{code:02x?}");
        }
    }

    /// ADR 0027: which x87 instructions a block calls for.
    #[test]
    fn x87_instructions_in_a_row_are_a_block_of_their_own() {
        let block_at = |code: &[u8]| translate(&guest(code, &[]), CODE, false).map(|b| b.starts.len());
        assert_eq!(block_at(&[0xd9, 0xe8, 0xd9, 0xeb, 0xde, 0xc1, 0x0f, 0x05]), Some(3)); // fld1; fldpi; faddp
        assert_eq!(block_at(&[0xdf, 0xe0, 0x0f, 0x05]), Some(1)); // fnstsw ax
        assert_eq!(block_at(&[0x66, 0xd9, 0x36, 0x0f, 0x05]), Some(1)); // fnstenv [rsi], the 16-bit layout
        assert_eq!(block_at(&[0x64, 0x41, 0xdd, 0x06, 0x0f, 0x05]), Some(1)); // fld qword fs:[r14]
        // An ordinary instruction is not theirs.
        assert_eq!(block_at(&[0xd9, 0xe8, 0x83, 0xc0, 0x01, 0x0f, 0x05]), Some(1));
        // Eight at most.
        assert_eq!(block_at(&[[0xd9u8, 0xe8].repeat(9), vec![0x0f, 0x05]].concat()), Some(8));
        // Those that read or write the flags are theirs too (R322): FCOMI,
        // FUCOMIP, FCMOVB, FCMOVNE.
        assert_eq!(block_at(&[0xd9, 0xe8, 0xdb, 0xf1, 0x0f, 0x05]), Some(2));
        for flags in [[0xdb, 0xf1], [0xdf, 0xe9], [0xda, 0xc1], [0xdb, 0xc9]] {
            assert_eq!(block_at(&[&flags[..], &[0x0f, 0x05]].concat()), Some(1), "{flags:02x?}");
        }
        // And those with a prefix that is not read: 67h, LOCK, a REX that another
        // prefix follows counts for nothing.
        assert_eq!(block_at(&[0x67, 0xd9, 0x06, 0x0f, 0x05]), None);
        assert_eq!(block_at(&[0xf0, 0xd9, 0x06, 0x0f, 0x05]), None);
    }

    /// ADR 0027: every opcode of the x87 with every ModRM, from three states of the
    /// stack, by blocks each checked and by blocks joined, held to the interpreter.
    #[test]
    fn every_x87_instruction_called_for_from_a_block_is_the_interpreters() {
        // fninit; and fldpi, fld1, fld qword [rdi], fld tbyte [rdi+10h]; and eight
        // pushed, which is full.
        let some = [0xdb, 0xe3, 0xd9, 0xeb, 0xd9, 0xe8, 0xdd, 0x07, 0xdb, 0x6f, 0x10];
        let full = [&[0xdb, 0xe3][..], &[0xd9, 0xe8, 0xd9, 0xeb].repeat(4)].concat();
        let preludes: [&[u8]; 3] = [&[0xdb, 0xe3], &some, &full];
        // fnstsw ax; fstp tbyte [rdi+300h]; syscall.
        let tail = [0xdf, 0xe0, 0xdb, 0xbf, 0x00, 0x03, 0x00, 0x00, 0x0f, 0x05];
        let mut code: Vec<u8> = Vec::new();
        let mut programs = Vec::new();
        for prelude in preludes {
            for op in 0xd8..=0xdfu8 {
                let mut forms: Vec<Vec<u8>> = (0xc0..=0xffu8).map(|modrm| vec![op, modrm]).collect();
                for r in 0..8u8 {
                    let r = r << 3;
                    forms.push(vec![op, r | 0x06]); // [rsi]
                    forms.push(vec![op, r | 0x46, 0x08]); // [rsi+8]
                    forms.push(vec![op, r | 0x86, 0x80, 0x00, 0x00, 0x00]); // [rsi+80h]
                    forms.push(vec![op, r | 0x44, 0x9e, 0x04]); // [rsi+rbx*4+4]
                    forms.push(vec![op, r | 0x04, 0x9d, 0x00, 0x01, 0x60, 0x00]); // [rbx*4+600100h], no base
                    forms.push(vec![op, r | 0x05]); // [rip+...], filled in below
                    forms.push(vec![0x41, op, r | 0x06]); // [r14]
                    forms.push(vec![0x66, op, r | 0x06]); // [rsi], the 16-bit layouts
                    forms.push(vec![0x64, op, r | 0x06]); // fs:[rsi]
                    forms.push(vec![0x41, 0x66, op, r | 0x06]); // [rsi]: a REX that a prefix follows is none
                }
                for mut form in forms {
                    programs.push(CODE + code.len() as u64);
                    code.extend(prelude);
                    if form.len() == 2 && form[1] & 0xc7 == 0x05 {
                        let next = CODE + (code.len() + 6) as u64;
                        form.extend(((DATA + 0x100 - next) as u32).to_le_bytes());
                    }
                    code.extend(&form);
                    code.extend(tail);
                }
            }
        }
        // What the operands are: doubles; and words a control word can be.
        let doubles: Vec<u8> = (0..512).flat_map(|i| (1.5f64 * (i as f64 - 40.0)).to_le_bytes()).collect();
        let mut words: Vec<u8> = (0..4096).map(|i| (i * 7 + 3) as u8).collect();
        for at in (0x100..0x200).step_by(0x40) {
            words[at..at + 4].copy_from_slice(&[0x7f, 0x03, 0x00, 0x00]);
        }
        let set = |c: &mut Cpu| {
            c.reg = [DATA + 0x100; 16];
            (c.reg[RBX], c.reg[crate::cpu::RDI], c.reg[crate::cpu::RSP], c.reg[14], c.fs_base) = (1, DATA + 0x200, DATA + 4096, DATA + 0x180, 0x40);
        };
        for data in [&doubles, &words] {
            for check in [true, false] {
                let mut m = guest(&code, data);
                let mut jit = Jit::new(check, 1).unwrap();
                let (mut ran, mut left) = (0, 0);
                for &rip in &programs {
                    // What the interpreter does not run to its end is not compared: an
                    // opcode not written, an exception unmasked by what was loaded.
                    let mut alone = Cpu::new(rip, DATA + 4096);
                    set(&mut alone);
                    m.log_writes();
                    let whole = loop {
                        match cpu::step(&mut alone, &mut m) {
                            Ok(Step::Syscall) => break true,
                            Ok(_) => {}
                            Err(_) => break false,
                        }
                    };
                    m.undo_writes();
                    if !whole {
                        left += 1;
                        continue;
                    }
                    both(&mut jit, &mut m, rip, &set);
                    ran += 1;
                }
                // Most are run, and in blocks: more of their instructions than two
                // to a program.
                assert!(ran > 2000 && left > 0, "{ran} run, {left} left");
                assert!(jit.stats.in_blocks > 3 * ran, "{} in blocks of {ran} programs", jit.stats.in_blocks);
            }
        }
    }

    /// R325: the operand's place is read when the block is made. Every form of
    /// address, with every register another number, a load and a store at each, by
    /// blocks each checked and by blocks joined, held to the interpreter.
    #[test]
    fn the_address_of_an_x87_operand_is_the_interpreters_in_every_form() {
        let mut forms: Vec<Vec<u8>> = Vec::new();
        let with = |prefix: &[u8], rex: u8, rest: &[u8]| -> Vec<u8> {
            let rex: &[u8] = if rex == 0x40 { &[] } else { &[rex] };
            [prefix, rex, &[0xdd][..], rest].concat()
        };
        let at = (DATA as u32).to_le_bytes();
        for base in 0..16u8 {
            let (rex, low) = (0x40 | base >> 3, base & 7);
            // A base that is RSP's or R12's number is named by SIB.
            let sib: &[u8] = if low == 4 { &[0x24] } else { &[] };
            // [base + DATA]; fs:[base + 8] and fs:[base - 8]; gs:[base].
            forms.push(with(&[], rex, &[&[0x80 | low][..], sib, &at].concat()));
            for near in [0x08, 0xf8] {
                forms.push(with(&[0x64], rex, &[&[0x40 | low][..], sib, &[near]].concat()));
            }
            if low != 5 {
                forms.push(with(&[0x65], rex, &[&[low][..], sib].concat()));
            }
        }
        for index in (0..16u8).filter(|&i| i != 4) {
            for scale in 0..4u8 {
                // [base + index * scale + DATA], the base RAX and R9; [index * scale + DATA].
                for base in [0u8, 9] {
                    let rex = 0x40 | (index >> 3) << 1 | base >> 3;
                    forms.push(with(&[], rex, &[&[0x84, scale << 6 | (index & 7) << 3 | base & 7][..], &at].concat()));
                }
                forms.push(with(&[], 0x40 | (index >> 3) << 1, &[&[0x04, scale << 6 | (index & 7) << 3 | 5][..], &at].concat()));
            }
        }
        // [rip + ...] behind REX and behind 66h, which make it longer: filled in below.
        forms.push(vec![0x41, 0xdd, 0x05]);
        forms.push(vec![0x66, 0xdd, 0x05]);
        let mut code: Vec<u8> = Vec::new();
        let mut programs = Vec::new();
        for form in &forms {
            // fld qword [...]; syscall. And fld1; fstp qword [...]; syscall.
            for store in [false, true] {
                programs.push(CODE + code.len() as u64);
                let mut form = form.clone();
                if store {
                    code.extend([0xd9, 0xe8]);
                    let modrm = form.iter().position(|&b| b == 0xdd).unwrap() + 1;
                    form[modrm] |= 3 << 3;
                }
                if form.len() == 3 && form[2] & 0xc7 == 0x05 {
                    let next = CODE + (code.len() + 7) as u64;
                    form.extend(((DATA + 0x300 - next) as u32).to_le_bytes());
                }
                code.extend(&form);
                code.extend([0x0f, 0x05]);
            }
        }
        let doubles: Vec<u8> = (0..512).flat_map(|i| (i as f64).to_le_bytes()).collect();
        let set = |c: &mut Cpu| {
            for (i, reg) in c.reg.iter_mut().enumerate() {
                *reg = 0x10 * (i as u64 + 1);
            }
            (c.fs_base, c.gs_base) = (DATA + 0x20, DATA + 0x800);
        };
        for check in [true, false] {
            let mut m = guest(&code, &doubles);
            let mut jit = Jit::new(check, 1).unwrap();
            for &rip in &programs {
                both(&mut jit, &mut m, rip, &set);
            }
            assert!(jit.stats.in_blocks >= programs.len() as u64 * 3 / 2, "{} in blocks of {} programs", jit.stats.in_blocks, programs.len());
        }
        // What one leaves: fld qword [rbx*8 + DATA], RBX 5, is the fifth double;
        // fstp qword [rdi]; syscall.
        let (_, m) = checked(&[0xdd, 0x04, 0xdd, at[0], at[1], at[2], at[3], 0xdd, 0x1f, 0x0f, 0x05], &doubles, &|c| (c.reg[RBX], c.reg[crate::cpu::RDI]) = (5, DATA + 0x400));
        assert_eq!(f64::from_bits(m.read_u64(DATA + 0x400).unwrap()), 5.0);
    }

    /// R325: what the operand's handling leaves, which the comparison with the
    /// interpreter cannot say, both being the one routine: ten bytes stored where they
    /// are pointed at, AX alone written by FNSTSW, and an instruction that is not
    /// written stopping as one.
    #[test]
    fn what_an_x87_operand_leaves_is_what_the_instruction_says() {
        let set = |c: &mut Cpu| (c.reg[RAX], c.reg[crate::cpu::RDI]) = (0x1234_5678_9abc_def0, DATA + 0x100);
        // fld1; fstp tbyte [rdi]; fld1; fnstsw ax; syscall.
        let (c, m) = checked(&[0xd9, 0xe8, 0xdb, 0x3f, 0xd9, 0xe8, 0xdf, 0xe0, 0x0f, 0x05], &[0xaa; 512], &set);
        assert_eq!(m.read_u64(DATA + 0x100).unwrap(), 1 << 63);
        assert_eq!(m.read_u16(DATA + 0x108).unwrap(), 0x3fff);
        assert_eq!(m.read_u16(DATA + 0x10a).unwrap(), 0xaaaa, "the bytes after the ten");
        // The top of the stack is 7 after one push.
        assert_eq!(c.reg[RAX], 0x1234_5678_9abc_3800);
        // fbld [rdi], which is not written.
        let mut m = guest(&[0xdf, 0x27, 0x0f, 0x05], &[0; 512]);
        let mut alone = Cpu::new(CODE, DATA + 4096);
        set(&mut alone);
        assert!(matches!(cpu::step(&mut alone, &mut m), Err(cpu::Stop::NotWritten(_))));
        for check in [true, false] {
            let mut c = Cpu::new(CODE, DATA + 4096);
            set(&mut c);
            let mut jit = Jit::new(check, 1).unwrap();
            assert!(matches!(jit.run(&mut c, &mut m), Event::Stop(cpu::Stop::NotWritten(_))));
            assert_eq!(c.rip, CODE);
        }
    }

    /// R322: the flags across the call. A comparison leaves a record that the jump
    /// after it is answered from, in a block; a conditional move reads the flags the
    /// blocks before it left as a record.
    #[test]
    fn the_x87_instructions_that_write_or_read_the_flags_are_called_for() {
        let set = |c: &mut Cpu| {
            (c.reg[RSI], c.reg[crate::cpu::RDI]) = (DATA, DATA + 0x100);
            c.rflags |= 0x8c4;
        };
        // cmp rax, rbx, whose record the comparison's is instead of; fninit;
        // fld qword [rsi+8]; fld qword [rsi]; and FUCOMI, FCOMI, FUCOMIP, FCOMIP of
        // ST(0) and ST(1): below, above, equal, and not numbers.
        let load = [0x48, 0x39, 0xd8, 0xdb, 0xe3, 0xdd, 0x46, 0x08, 0xdd, 0x06];
        let compares: Vec<Vec<u8>> = [[0xdb, 0xe9], [0xdb, 0xf1], [0xdf, 0xe9], [0xdf, 0xf1]].iter().map(|c| [&load[..], c].concat()).collect();
        let compares: Vec<&[u8]> = compares.iter().map(|c| &c[..]).collect();
        for (a, b) in [(1.0f64, 2.0f64), (2.0, 1.0), (3.5, 3.5), (f64::NAN, 1.0), (1.0, f64::NAN), (-0.0, 0.0)] {
            for (x, y) in [(1u64, 2u64), (1 << 63, 1)] {
                under_every_condition(&compares, &[a.to_le_bytes(), b.to_le_bytes()].concat(), &|c| {
                    set(c);
                    (c.reg[RAX], c.reg[RBX]) = (x, y);
                });
            }
        }
        // The jump after the comparison is a block's: fninit; fld1; fldz; fucomi;
        // jp; ja; syscall, which nothing leaves for the interpreter.
        let mut m = guest(&[0xdb, 0xe3, 0xd9, 0xe8, 0xd9, 0xee, 0xdb, 0xe9, 0x7a, 0x02, 0x77, 0x00, 0x0f, 0x05], &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        both(&mut jit, &mut m, CODE, &set);
        assert_eq!((jit.stats.left_for_interpreter, jit.stats.in_blocks), (0, 6));
        // cmp rax, rbx; fninit; fld1; fldz; and each FCMOVcc of ST(0) from ST(1);
        // fstp tbyte [rdi]: under every condition after it, the record being then
        // "as RFLAGS has them".
        let moves: Vec<Vec<u8>> = [0xdau8, 0xdb]
            .iter()
            .flat_map(|&op| (0..4u8).map(move |cc| vec![0x48, 0x39, 0xd8, 0xdb, 0xe3, 0xd9, 0xe8, 0xd9, 0xee, op, 0xc1 | cc << 3, 0xdb, 0x3f]))
            .collect();
        let moves: Vec<&[u8]> = moves.iter().map(|c| &c[..]).collect();
        for (a, b) in [(1u64, 2u64), (2, 1), (5, 5), (3, 0x1_0000_0003), (1 << 63, 1), (0xf0, 0x0f)] {
            under_every_condition(&moves, &[], &|c| {
                set(c);
                (c.reg[RAX], c.reg[RBX]) = (a, b);
            });
        }
        // And from blocks joined, where the record is in the registers alone:
        // mov ecx, 41; again: cmp rax, rbx; fninit; fld1; fldz; fcmovb st, st(1);
        // fstp tbyte [rdi]; xchg rax, rbx; sub ecx, 1; jne again; syscall. Below,
        // and not, in turn.
        let turns = [
            0xb9, 41, 0, 0, 0, 0x48, 0x39, 0xd8, 0xdb, 0xe3, 0xd9, 0xe8, 0xd9, 0xee, 0xda, 0xc1, 0xdb, 0x3f, 0x48, 0x93, 0x83, 0xe9, 0x01, 0x75, 0xec, 0x0f, 0x05,
        ];
        for (a, b) in [(1u64, 2u64), (2, 1)] {
            let (_, m) = checked(&turns, &[], &|c| {
                set(c);
                (c.reg[RAX], c.reg[RBX]) = (a, b);
            });
            // The last turn compared them as they were given, and the one before
            // it the other way round: what it stored is the one only if it moved.
            let mut stored = [0u8; 10];
            m.read_bytes(DATA + 0x100, &mut stored).unwrap();
            assert_eq!(stored != [0u8; 10], a < b, "{a} and {b}");
        }
    }

    /// ADR 0027, point 4: an x87 instruction that is not finished is left for the
    /// interpreter with nothing changed, and stops as the interpreter's does.
    #[test]
    fn an_x87_instruction_in_a_block_that_is_not_finished_is_the_interpreters() {
        let programs: [(&[u8], &str); 5] = [
            // fld1; fstp qword [rdx], RDX nowhere; syscall.
            (&[0xd9, 0xe8, 0xdd, 0x1a, 0x0f, 0x05], "a store that faults"),
            // fld1; fadd qword [rdx]; syscall.
            (&[0xd9, 0xe8, 0xdc, 0x02, 0x0f, 0x05], "a load that faults"),
            // fld1; fnsave [rdx+rsi-90_0000h+fa0h]: 108 bytes, the page's last 96 there.
            (&[0xd9, 0xe8, 0xdd, 0xb4, 0x32, 0xa0, 0x0f, 0x70, 0xff, 0x0f, 0x05], "a store that faults part of the way"),
            // fninit; fldcw [rsi] (the invalid operation unmasked); fstp st(0) of an
            // empty stack; fld1, which waits; syscall.
            (&[0xdb, 0xe3, 0xd9, 0x2e, 0xdd, 0xd8, 0xd9, 0xe8, 0x0f, 0x05], "an exception unmasked"),
            // or eax, -1; and the same with FUCOMI waiting: the flags are OR's still
            // (R322).
            (&[0x83, 0xc8, 0xff, 0xdb, 0xe3, 0xd9, 0x2e, 0xdd, 0xd8, 0xdb, 0xe9, 0x0f, 0x05], "a comparison that an exception unmasked stops"),
        ];
        for (code, what) in programs {
            for check in [true, false] {
                let set = |c: &mut Cpu| (c.reg[RDX], c.reg[RSI]) = (0x90_0000, DATA);
                let mut m = guest(code, &[0x7e, 0x03]);
                let mut alone = Cpu::new(CODE, DATA + 4096);
                set(&mut alone);
                m.log_writes();
                let stopped = loop {
                    match cpu::step(&mut alone, &mut m) {
                        Ok(Step::Next) => {}
                        Ok(_) => panic!("{what}: the interpreter ran it all"),
                        Err(stop) => break stop,
                    }
                };
                let wrote = m.undo_writes();
                let mut jit = Jit::new(check, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                set(&mut c);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("{what}: it went on") };
                assert_eq!(stop, stopped, "{what}");
                assert_eq!(differs(&alone, &c, &wrote, &m), None, "{what}");
                assert!(jit.stats.in_blocks >= 1, "{what}: no block ran");
            }
        }
    }

    /// ADR 0027, point 6: `--jit-check` sees the x87.
    #[test]
    fn the_check_of_a_block_compares_the_x87() {
        // fld1; syscall.
        let mut m = guest(&[0xd9, 0xe8, 0x0f, 0x05], &[]);
        let before = Cpu::new(CODE, DATA + 4096);
        let mut after = before.clone();
        cpu::step(&mut after, &mut m).unwrap();
        (after.rip, after.steps) = (before.rip, before.steps);
        let said = differs(&before, &after, &[], &m).expect("they differ");
        assert!(said.contains("the x87 (") && said.contains("the x87 in use 0 -> 1"), "{said}");
        after.in_use = 0;
        assert!(differs(&before, &after, &[], &m).is_some_and(|said| !said.contains("in use")));
        assert_eq!(differs(&after, &after, &[], &m), None);
    }

    /// ADR 0027, point 2: the XMM registers a block has loaded, and what the blocks'
    /// arithmetic has raised in the host's flags, are as they were after the call.
    #[test]
    fn an_x87_instruction_called_for_keeps_the_xmm_registers_and_the_hosts_flags() {
        // mov ecx, 3; again: addsd xmm1, xmm2; fldpi; fsqrt; fsin; fld qword [rsi];
        // fdivp; divsd xmm3, xmm1 (not exact); fstp tbyte [rdi]; movaps xmm9, xmm15;
        // sub ecx, 1; jne again; syscall.
        let code = [
            0xb9, 3, 0, 0, 0, 0xf2, 0x0f, 0x58, 0xca, 0xd9, 0xeb, 0xd9, 0xfa, 0xd9, 0xfe, 0xdd, 0x06, 0xde, 0xf9, 0xf2, 0x0f, 0x5e, 0xd9, 0xdb, 0x3f, 0x45, 0x0f, 0x28, 0xcf, 0x83,
            0xe9, 0x01, 0x75, 0xe3, 0x0f, 0x05,
        ];
        let data = 3.0f64.to_le_bytes();
        let set = |c: &mut Cpu| {
            (c.reg[RSI], c.reg[crate::cpu::RDI]) = (DATA, DATA + 0x100);
            for i in 0..16 {
                (c.xmm[2 * i], c.xmm[2 * i + 1]) = ((1.25 + i as f64).to_bits(), 0x1111_1111_1111_1111 * i as u64);
            }
        };
        let (c, _) = checked(&code, &data, &set);
        // The division's result is not exact, and nothing else of SSE's raised
        // anything: the x87's square root, in the host's floats, is not MXCSR's.
        assert_eq!(c.mxcsr & 0x3f, 0x20);
        assert_eq!((c.xmm[18], c.xmm[19], c.xmm[31]), ((1.25 + 15.0f64).to_bits(), 0x1111_1111_1111_1111 * 15, 0x1111_1111_1111_1111 * 15));
        // With nothing of SSE's that is not exact, MXCSR has no flag: what the x87
        // raised in the host's flags between two of SSE's instructions is not kept.
        let mut exact = code;
        exact[19..23].copy_from_slice(&[0xf2, 0x0f, 0x58, 0xd9]); // addsd xmm3, xmm1
        let (c, _) = checked(&exact, &data, &set);
        assert_eq!(c.mxcsr & 0x3f, 0);
    }

    /// R318: BT of memory by a constant, which is taken by the operand's width.
    #[test]
    fn a_bit_of_memory_tested_by_a_constant() {
        // bt dword/qword [rsi], n; [rsi+8], n; [rsi+rbx*4+4], n; [rsp+10h], n.
        let mut tests: Vec<Vec<u8>> = Vec::new();
        for rex in [&[][..], &[0x48][..]] {
            for n in [0u8, 5, 12, 31, 32, 63, 200] {
                tests.push([rex, &[0x0f, 0xba, 0x26, n]].concat());
                tests.push([rex, &[0x0f, 0xba, 0x66, 0x08, n]].concat());
                tests.push([rex, &[0x0f, 0xba, 0x64, 0x9e, 0x04, n]].concat());
                tests.push([rex, &[0x0f, 0xba, 0x64, 0x24, 0x10, n]].concat());
            }
        }
        // And the last four bytes of the page, with nothing mapped after: no more
        // than the operand is read.
        assert!(guest(&[0x90], &[]).read_u8(DATA + 4096).is_err());
        let edge: Vec<Vec<u8>> = [0u8, 31, 40].iter().map(|&n| vec![0x0f, 0xba, 0xa6, 0xfc, 0x0f, 0x00, 0x00, n]).collect();
        let words = [0u64, u64::MAX, 0x8000_0000_0000_0020, 0x1_0000_1000, 0x7fff_ffff_ffff_efdf];
        let data = |case: usize| (0..8).flat_map(|i| words[(case + i) % words.len()].to_le_bytes()).collect::<Vec<u8>>();
        let set = |case: usize, c: &mut Cpu| {
            (c.reg[RSI], c.reg[RBX], c.reg[RDX]) = (DATA, 1, 0x100);
            // The words on the stack too.
            c.reg[crate::cpu::RSP] = DATA + 0x10;
            c.reg[RAX] = case as u64;
            // Flags that a bit test leaves and the instruction after writes over.
            c.rflags |= 0x8c4;
        };
        // Read by setc and by adc, then all written over: in one block, checked.
        let mut list = Vec::new();
        for t in tests.iter().chain(&edge) {
            list.push(([&t[..], &[0x0f, 0x92, 0xc1, 0x83, 0xc2, 0x05]].concat(), 3));
            list.push(([&t[..], &[0x83, 0xd2, 0x00]].concat(), 2));
        }
        let n = sse(&list, words.len(), &data, &set);
        assert_eq!(n as usize, list.len() * words.len());
        // Read by a jump on the carry (jc over; add edx, 1; over: add edx, 2), and
        // by every condition where nothing writes the flags again, after a compare.
        for t in &tests {
            let code = [&t[..], &[0x72, 0x03, 0x83, 0xc2, 0x01, 0x83, 0xc2, 0x02, 0x0f, 0x05]].concat();
            assert_eq!(shape(&code, false).0, 4, "{t:02x?}");
            let mut m = guest(&code, &[]);
            let mut jit = Jit::new(false, 1).unwrap();
            let mut taken = 0;
            for case in 0..words.len() {
                m.write_bytes(DATA, &data(case)).unwrap();
                let c = both(&mut jit, &mut m, CODE, &|c| set(case, c));
                taken += (c.reg[RDX] == 0x102) as usize;
            }
            assert!(taken > 0 && taken < words.len(), "{t:02x?}: both ways");
        }
        // (At the page's end the host does not fault, which would be put right by
        // the interpreter and seen by nothing else.)
        for t in &edge {
            let mut m = guest(&[&t[..], &[0x0f, 0x05]].concat(), &[]);
            let mut jit = Jit::new(false, 1).unwrap();
            both(&mut jit, &mut m, CODE, &|c| set(0, c));
            assert_eq!((jit.stats.faults, jit.stats.in_blocks), (0, 1), "{t:02x?}");
        }
        let after: Vec<Vec<u8>> = tests.iter().step_by(3).map(|t| [&[0x39, 0xd1][..], t].concat()).collect();
        let after: Vec<&[u8]> = after.iter().map(|t| &t[..]).collect();
        for case in 0..words.len() {
            for (x, y) in [(1u64, 2u64), (2, 1), (5, 5), (0x8000_0000, 1)] {
                under_every_condition(&after, &data(case), &|c| {
                    (c.reg[RSI], c.reg[RBX], c.reg[crate::cpu::RCX], c.reg[RDX]) = (DATA, 1, x, y);
                    c.reg[crate::cpu::RSP] = DATA + 0x10;
                    c.rflags |= 0x8c4;
                });
            }
        }
    }

    /// The carry a bit test of `a` by `b` (or by its own constant) gives.
    fn carry_of(test: &[u8], a: u64, b: u64) -> bool {
        let wide = test[0] == 0x48;
        let rest = &test[wide as usize..];
        let n = if rest[1] == 0xba { rest[3] as u64 } else { b } & if wide { 63 } else { 31 };
        a >> n & 1 != 0
    }

    #[test]
    fn a_no_operation_of_two_bytes_is_in_its_block() {
        // xchg ax, ax; add edx, 1; syscall
        let code = [0x66, 0x90, 0x83, 0xc2, 0x01, 0x0f, 0x05];
        let (c, _) = checked(&code, &[], &|c| c.reg[RAX] = 0x1234_5678);
        assert_eq!((c.reg[RAX], c.reg[RDX], shape(&code, true).0), (0x1234_5678, 1, 2));
    }
    #[test]
    fn a_change_of_mapping_forgets_what_was_made_there_and_nothing_else() {
        // mov edx, 7; syscall at CODE; then the page is mapped anew with mov edx, 9.
        let mut m = guest(&[0xba, 7, 0, 0, 0, 0x0f, 0x05], &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let run = |jit: &mut Jit, m: &mut Mem| {
            let mut c = Cpu::new(CODE, DATA + 4096);
            assert!(matches!(jit.run(&mut c, m), Event::Syscall));
            c.reg[RDX]
        };
        assert_eq!(run(&mut jit, &mut m), 7);
        // A change somewhere else (memory for data, which is nearly every change):
        // the block is kept and run again.
        m.map(DATA + 0x10_0000, 4096, R | W).unwrap();
        jit.guest_changed(DATA + 0x10_0000, DATA + 0x10_1000, &mut m);
        assert_eq!((run(&mut jit, &mut m), jit.stats.blocks, jit.stats.entered), (7, 1, 2));
        // The code's own page mapped anew with other code: what was made is dropped,
        // and the new code is what runs.
        m.map(CODE, 4096, R | W).unwrap();
        m.write_bytes(CODE, &[0xba, 9, 0, 0, 0, 0x0f, 0x05]).unwrap();
        m.protect(CODE, 4096, R | X).unwrap();
        jit.guest_changed(CODE, CODE + 4096, &mut m);
        assert_eq!((run(&mut jit, &mut m), jit.stats.blocks), (9, 2));
        // A range that only begins before the code's page reaches it too.
        m.map(CODE, 4096, R | W).unwrap();
        m.write_bytes(CODE, &[0xba, 11, 0, 0, 0, 0x0f, 0x05]).unwrap();
        m.protect(CODE, 4096, R | X).unwrap();
        jit.guest_changed(CODE - 0x10_0000, CODE + 1, &mut m);
        assert_eq!((run(&mut jit, &mut m), jit.stats.blocks), (11, 3));
    }
    #[test]
    fn a_block_looks_for_a_signal_where_it_is_come_back_to() {
        // The look: a branch if the top bit of the count is set (wherever to). It is
        // every block's first word (R225).
        let look = a64::tbnz_top(27, 0);
        let made = |code: &[u8]| translate(&guest(code, &[]), CODE, false).unwrap().words;
        for code in [&[0x83, 0xc2, 0x01, 0x0f, 0x05][..], &[0x83, 0xea, 0x01, 0x75, 0xfb, 0x0f, 0x05], &[0x83, 0xc2, 0x01, 0xc3]] {
            assert_eq!(made(code)[0] & !(0x3fff << 5), look);
        }
        // A way out says whether it goes on or back, by the low bit of the address
        // it leaves for r64m (T1 made from x30, which the way's `bl` wrote, less
        // four or three: R228): a jump forward, and a jump back.
        let says = |code: &[u8]| -> Vec<u32> { made(code).iter().filter(|&&w| w & 0xffc0_03ff == 0xd100_03d1).map(|w| 4 - (w >> 10 & 0xfff)).collect() };
        assert_eq!(says(&[0x83, 0xc2, 0x01, 0xeb, 0x02, 0x90, 0x90, 0x0f, 0x05]), [1]);
        assert_eq!(says(&[0x83, 0xea, 0x01, 0xeb, 0xf0]), [0]);
        // Two blocks that go round: the jump on is joined past the second's look, the
        // jump back to the first's look.
        //   a: add edx, 1; jmp b; b: sub ebx, 1; jne a; syscall
        let code = [0x83, 0xc2, 0x01, 0xeb, 0x00, 0x83, 0xeb, 0x01, 0x75, 0xf6, 0x0f, 0x05];
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let mut c = Cpu::new(CODE, DATA + 4096);
        c.reg[RBX] = 1000;
        assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall));
        assert_eq!((c.reg[RDX], c.reg[RBX]), (1000, 0));
        let block = |rip: u64| match jit.places.get(&rip) {
            Some(&Place::Block(id)) => &jit.blocks[id],
            _ => panic!("no block at {rip:#x}"),
        };
        let goes = |site: u64| {
            let w = unsafe { (site as *const u32).read() };
            let words = if w & 0xff00_0010 == 0x5400_0000 { ((w << 8) as i32 >> 13) as i64 } else { ((w << 6) as i32 >> 6) as i64 };
            site.wrapping_add((words * 4) as u64)
        };
        let (a, b) = (block(CODE), block(CODE + 5));
        assert!(!a.incoming.is_empty() && !b.incoming.is_empty());
        assert!(a.incoming.iter().all(|&(site, _)| goes(site) == a.code as u64));
        assert!(b.incoming.iter().all(|&(site, _)| goes(site) == b.code as u64 + 4));
        // A loop is left when the word is set, at its start, with what it had done.
        let code = [0x83, 0xc2, 0x01, 0x83, 0xeb, 0x01, 0x75, 0xf8, 0x0f, 0x05];
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let mut c = Cpu::new(CODE, DATA + 4096);
        c.reg[RBX] = 1000;
        c.kick = 1;
        assert!(matches!(jit.run(&mut c, &mut m), Event::Signal));
        assert_eq!((c.rip, c.steps), (CODE, 0));
        c.kick = 0;
        assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall));
        assert_eq!((c.reg[RDX], c.reg[RBX]), (1000, 0));
    }

    #[test]
    fn a_thread_that_has_made_many_blocks_makes_one_at_a_first_arrival() {
        // add edx, 1; syscall: come to once. With `HOT` that is not enough for a
        // block; once the thread has made `long` blocks it is (R226).
        let code = [0x83, 0xc2, 0x01, 0x0f, 0x05];
        for (long, blocks) in [(u64::MAX, 0), (0, 1)] {
            let mut m = guest(&code, &[]);
            let mut jit = Jit::new(false, HOT).unwrap();
            jit.long = long;
            let mut c = Cpu::new(CODE, DATA + 4096);
            assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall));
            assert_eq!((c.reg[RDX], jit.stats.blocks), (1, blocks));
        }
        assert_eq!(Jit::settling(false).unwrap().long, LONG);
    }

    #[test]
    fn a_waiting_signal_makes_a_return_miss_the_table() {
        // A loop that goes round by a return alone (RAX is its own start):
        //   sub ebx, 1; jz out; push rax; ret; out: syscall
        // Nothing in it comes to the look (R224). Once the table has its place it goes round
        // in generated code; with the thread's word set the way in gives it the
        // table with every place empty, and it is out after one round.
        let code = [0x83, 0xeb, 0x01, 0x74, 0x02, 0x50, 0xc3, 0x0f, 0x05];
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let mut c = Cpu::new(CODE, DATA + 4096);
        (c.reg[RAX], c.reg[RBX]) = (CODE, 1000);
        assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall));
        assert_eq!(c.reg[RBX], 0);
        let Some(&Place::Block(id)) = jit.places.get(&CODE) else { panic!("no block at the loop's start") };
        // (By its second way in, as a lookup comes to it: past the look.)
        let past = unsafe { jit.blocks[id].code.add(4) };
        (c.rip, c.reg[RBX], c.kick, c.no_table) = (CODE, 1000, 1, jit.none.as_ptr() as u64);
        unsafe { enter(&mut c, past, m.base(), jit.table.as_ptr()) };
        assert_eq!((c.rip, c.reg[RBX]), (CODE, 999));
        c.kick = 0;
        unsafe { enter(&mut c, past, m.base(), jit.table.as_ptr()) };
        assert_eq!(c.reg[RBX], 0);
    }

    #[test]
    fn inc_and_dec_keep_the_carry_and_write_the_rest() {
        // inc/dec of EAX and RAX; every condition after; the carry before both ways.
        //   stc or clc is not translated, so the carry comes from cmp ebx, 1 (EBX 0 or 1):
        //   cmp ebx, 1; inc/dec; jcc taken; mov edx, 1; jmp end; taken: mov edx, 2;
        //   end: adc edx, 0; syscall
        // The ADC reads the carry the INC kept, from the record: the jump before it
        // ended the block the INC was in.
        let values = [0u64, 1, 2, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, 0x7fff_ffff_ffff_ffff, 1 << 63, u64::MAX, 0x1_0000_0000];
        let mut code = Vec::new();
        let mut programs = Vec::new();
        for form in [&[0xff, 0xc0][..], &[0xff, 0xc8], &[0x48, 0xff, 0xc0], &[0x48, 0xff, 0xc8]] {
            for cc in 0..16u8 {
                programs.push(CODE + code.len() as u64);
                code.extend([0x83, 0xfb, 0x01]);
                code.extend(form);
                code.extend([0x70 | cc, 7, 0xba, 1, 0, 0, 0, 0xeb, 5, 0xba, 2, 0, 0, 0, 0x83, 0xd2, 0x00, 0x0f, 0x05]);
            }
        }
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(true, 1).unwrap();
        let mut joined = Jit::new(false, 1).unwrap();
        for &at in &programs {
            for &v in &values {
                for carry in [0u64, 1] {
                    let set = |c: &mut Cpu| (c.reg[RAX], c.reg[RBX]) = (v, 1 - carry);
                    both(&mut jit, &mut m, at, &set);
                    let c = both(&mut joined, &mut m, at, &set);
                    assert!(matches!(c.reg[RDX], 1..=3));
                }
            }
        }
        assert!(jit.stats.checked as usize >= programs.len());
        // Of memory, at both widths, the flags read by SETcc in the same block and
        // then by a jump on the carry in the next.
        //   cmp ebx, 1; inc/dec [rsi]; seto dl; jmp +0; jc over; add edx, 4; over: syscall
        for form in [&[0xff, 0x06][..], &[0xff, 0x0e], &[0x48, 0xff, 0x06], &[0x48, 0xff, 0x0e]] {
            for &v in &values {
                for carry in [0u64, 1] {
                    let code = [&[0x83, 0xfb, 0x01][..], form, &[0x0f, 0x90, 0xc2, 0xeb, 0x00, 0x72, 0x03, 0x83, 0xc2, 0x04, 0x0f, 0x05]].concat();
                    let (c, m) = checked(&code, &v.to_le_bytes(), &|c| {
                        (c.reg[RSI], c.reg[RBX], c.reg[RDX]) = (DATA, 1 - carry, 0);
                    });
                    let wide = form[0] == 0x48;
                    let dec = form[form.len() - 1] == 0x0e;
                    let mask = if wide { u64::MAX } else { 0xffff_ffff };
                    let want = if dec { v.wrapping_sub(1) } else { v.wrapping_add(1) } & mask | v & !mask;
                    assert_eq!(m.read_u64(DATA).unwrap(), want, "{form:02x?} of {v:#x}");
                    let sign = if wide { 1 << 63 } else { 1 << 31 };
                    let over = if dec { v & mask == sign } else { v & mask == sign - 1 };
                    assert_eq!(c.reg[RDX], over as u64 + 4 * (1 - carry), "{form:02x?} of {v:#x}, carry {carry}");
                }
            }
        }
    }

    #[test]
    fn a_carry_goes_round_a_loop_through_dec_and_a_jump_without_leaving_blocks() {
        // Four words at RSI added to (or taken from) by four at RDI, as hand-written
        // code does it: the carry of one round is the next round's, kept by DEC (or
        // INC) across the jump.
        //   cmp ebx, 1          (the carry in: EBX 0 sets it)
        //   top: mov rax, [rsi]; adc/sbb rax, [rdi]; mov [rsi], rax
        //        lea rsi, [rsi+8]; lea rdi, [rdi+8]; dec ecx / inc rcx; jnz top
        //   setc dl; syscall
        let a = [u64::MAX, u64::MAX, 0, 5];
        let b = [1u64, 0, 0, 7];
        let data: Vec<u8> = a.iter().chain(&b).flat_map(|v| v.to_le_bytes()).collect();
        for sub in [false, true] {
            for (count, start) in [(&[0xff, 0xc9][..], 4u64), (&[0x48, 0xff, 0xc1], (-4i64) as u64)] {
                for carry in [0u64, 1] {
                    let mut code = vec![0x83, 0xfb, 0x01, 0x48, 0x8b, 0x06, 0x48, if sub { 0x1b } else { 0x13 }, 0x07, 0x48, 0x89, 0x06];
                    code.extend([0x48, 0x8d, 0x76, 0x08, 0x48, 0x8d, 0x7f, 0x08]);
                    code.extend(count);
                    let back = 3i64 - (code.len() as i64 + 2);
                    code.extend([0x75, back as u8, 0x0f, 0x92, 0xc2, 0x0f, 0x05]);
                    let set = |c: &mut Cpu| {
                        (c.reg[RSI], c.reg[7], c.reg[1], c.reg[RBX], c.reg[RDX]) = (DATA, DATA + 32, start, 1 - carry, 0);
                    };
                    let (c, m) = checked(&code, &data, &set);
                    // What it should be, a word at a time.
                    let mut want = [0u64; 4];
                    let mut k = carry;
                    for i in 0..4 {
                        let (r, k1) = if sub { a[i].overflowing_sub(b[i]) } else { a[i].overflowing_add(b[i]) };
                        let (r, k2) = if sub { r.overflowing_sub(k) } else { r.overflowing_add(k) };
                        (want[i], k) = (r, (k1 | k2) as u64);
                    }
                    let got: Vec<u64> = (0..4).map(|i| m.read_u64(DATA + 8 * i).unwrap()).collect();
                    assert_eq!((&got[..], c.reg[RDX]), (&want[..], k), "sub {sub}, carry {carry}");
                    // And all of it in blocks but the two at the end (SETC asks for
                    // the carry, which the host's flags after a DEC do not say, and
                    // the SYSCALL): nothing in the loop is the interpreter's.
                    let mut m = guest(&code, &data);
                    let mut jit = Jit::new(false, 1).unwrap();
                    let mut c = Cpu::new(CODE, DATA + 4096);
                    set(&mut c);
                    assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall));
                    assert_eq!(jit.stats.in_blocks, c.steps - 2, "sub {sub}, by {count:02x?}");
                }
            }
        }
    }

    #[test]
    fn leave_a_push_of_an_operand_a_hint_and_a_prefix_that_does_nothing() {
        // push rbp; mov rbp, rsp; sub rsp, 32; leave
        // push qword [rsi]; push r8 (FFh /6); pop rax; pop rbx
        // prefetcht0 [rsi]; 67h mul rbx; 67h mov rdi, rax; syscall
        let code = [
            0x55, 0x48, 0x89, 0xe5, 0x48, 0x83, 0xec, 0x20, 0xc9, 0xff, 0x36, 0x41, 0xff, 0xf0, 0x58, 0x5b, 0x0f, 0x18, 0x0e, 0x67, 0x48,
            0xf7, 0xe3, 0x67, 0x48, 0x89, 0xc7, 0x0f, 0x05,
        ];
        let (c, _) = checked(&code, &0x1_0000_0003u64.to_le_bytes(), &|c| {
            (c.reg[RSI], c.reg[8], c.reg[5]) = (DATA, 0x2_0000_0005, 0x1234);
        });
        assert_eq!((c.reg[5], c.reg[4]), (0x1234, DATA + 4096));
        assert_eq!((c.reg[RAX], c.reg[RDX], c.reg[7]), (0x0000_000b_0000_000f, 2, 0x0000_000b_0000_000f));
        let mut m = guest(&code, &0x1_0000_0003u64.to_le_bytes());
        let mut jit = Jit::new(false, 1).unwrap();
        let mut c = Cpu::new(CODE, DATA + 4096);
        c.reg[RSI] = DATA;
        assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall));
        assert_eq!(jit.stats.in_blocks, c.steps - 1);
    }

    #[test]
    fn inc_and_dec_whose_flags_nothing_reads() {
        // inc eax; add edx, 1; syscall: the flags are written over at once.
        let (c, _) = checked(&[0xff, 0xc0, 0x83, 0xc2, 0x01, 0x0f, 0x05], &[], &|c| (c.reg[RAX], c.reg[RDX]) = (0xffff_ffff, 6));
        assert_eq!((c.reg[RAX], c.reg[RDX]), (0, 7));
        // A count down with both ways of the jump writing the flags over:
        //   top: add edx, 3; dec rbx; jnz top; add edx, 1; syscall
        let code = [0x83, 0xc2, 0x03, 0x48, 0xff, 0xcb, 0x75, 0xf8, 0x83, 0xc2, 0x01, 0x0f, 0x05];
        let (c, _) = checked(&code, &[], &|c| (c.reg[RBX], c.reg[RDX]) = (50, 0));
        assert_eq!((c.reg[RBX], c.reg[RDX]), (0, 151));
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let mut c = Cpu::new(CODE, DATA + 4096);
        c.reg[RBX] = 50;
        assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall));
        assert_eq!(jit.stats.in_blocks, c.steps - 1);
    }

    #[test]
    fn an_adc_takes_its_carry_from_the_block_before_and_what_is_left_goes_back_to_blocks() {
        // add rax, rbx; jmp +0; adc rdx, 0; add esi, 1; syscall: the ADC begins a
        // block and finds the addition's record. All of it is in blocks.
        let wide = [0x48, 0x01, 0xd8, 0xeb, 0x00, 0x48, 0x83, 0xd2, 0x00, 0x83, 0xc6, 0x01, 0x0f, 0x05];
        // The same after an addition of 32 bits, a subtraction or a compare of 32
        // or 64, and a logical operation of any width: the record tells the carry
        // (R319; before it these were the interpreter's, and the instruction after
        // in a block again: before R043 the interpreter went on to the next jump).
        // After what the record does not tell it by (an addition of 8 bits, a
        // subtraction of 16, a shift), the ADC is the interpreter's.
        let firsts: [(&[u8], u64); 16] = [
            (&[0x01, 0xd8], 1),
            (&[0x48, 0x29, 0xd8], 1),
            (&[0x29, 0xd8], 1),
            (&[0x48, 0x39, 0xd8], 1),
            (&[0x39, 0xd8], 1),
            (&[0x48, 0x21, 0xd8], 1),
            (&[0x31, 0xd8], 1),
            (&[0x84, 0xd8], 1),
            (&[0x66, 0x85, 0xd8], 1),
            (&[0x08, 0xd8], 1),
            (&[0x00, 0xd8], 2),
            (&[0x66, 0x29, 0xd8], 2),
            (&[0x38, 0xd8], 2),
            (&[0x48, 0xc1, 0xe0, 0x03], 2),
            // (Multiplications, whose carry is that the upper half is not empty.)
            (&[0x0f, 0xaf, 0xc3], 2),
            (&[0xf7, 0xe3], 2),
        ];
        // And what takes the carry: adc rdx, 0; sbb edx, 0; dec edx and then every
        // flag read (pushfq; pop rdi), which is where a DEC needs it.
        let takers: [&[u8]; 3] = [&[0x48, 0x83, 0xd2, 0x00], &[0x83, 0xda, 0x00], &[0xff, 0xca, 0x9c, 0x5f]];
        let mut list: Vec<(Vec<u8>, u64)> = vec![(wide.to_vec(), 1)];
        for (first, interpreted) in firsts {
            for (k, taker) in takers.iter().enumerate() {
                // (PUSHFQ is the interpreter's too.)
                list.push(([first, &[0xeb, 0x00], taker, &[0x83, 0xc6, 0x01, 0x0f, 0x05]].concat(), interpreted + (k == 2) as u64));
            }
        }
        for (code, interpreted) in &list {
            for (a, b) in [(u64::MAX, 1u64), (5, 6), (6, 5), (0xffff_ffff, 1), (1 << 63, 1 << 63), (0x1_0000_0000, 0xffff_ffff), (0x80, 0x180), (0, 0), (0x1_0000, 0x1_0000)] {
                let set = |c: &mut Cpu| (c.reg[RAX], c.reg[RBX], c.reg[RDX], c.reg[RSI]) = (a, b, 10, 0);
                let (c, _) = checked(code, &[], &set);
                assert_eq!(c.reg[RSI], 1);
                if code.len() == wide.len() && code[0] == 0x48 && code[1] == 0x01 {
                    assert_eq!(c.reg[RDX], 10 + a.checked_add(b).is_none() as u64);
                }
                let mut m = guest(code, &[]);
                let mut jit = Jit::new(false, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                set(&mut c);
                assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall));
                assert_eq!(jit.stats.in_blocks, c.steps - interpreted, "{code:02x?} of {a:x} and {b:x}");
            }
        }
    }

    #[test]
    fn the_bytes_top_bits_a_lower_half_from_memory_and_the_smaller_and_larger_bytes() {
        // pmovmskb eax, xmm1; pmovmskb r8d, xmm2; pmovmskb ebx, xmm8
        // movlpd xmm3, [rsi]; movlps xmm4, [rsi+8]
        // pminub xmm5, xmm1; pmaxub xmm6, [rsi]; syscall
        let code = [
            0x66, 0x0f, 0xd7, 0xc1, 0x66, 0x44, 0x0f, 0xd7, 0xc2, 0x66, 0x41, 0x0f, 0xd7, 0xd8, 0x66, 0x0f, 0x12, 0x1e, 0x0f, 0x12, 0x66,
            0x08, 0x66, 0x0f, 0xda, 0xe9, 0x66, 0x0f, 0xde, 0x36, 0x0f, 0x05,
        ];
        let data: Vec<u8> = (0..16u8).map(|i| i.wrapping_mul(37) ^ 0x5a).collect();
        let values: [(u64, u64); 6] = [
            (0, 0),
            (u64::MAX, u64::MAX),
            (0x8000_0000_0000_0080, 0x0080_0000_0000_8000),
            (0x7f7f_7f7f_7f7f_7f7f, 0x8080_8080_8080_8080),
            (0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210),
            (0xff00_ff00_ff00_ff00, 0x00ff_00ff_00ff_00ff),
        ];
        let mask = |(lo, hi): (u64, u64)| (0..16).fold(0u64, |m, i| m | ((if i < 8 { lo >> (8 * i + 7) } else { hi >> (8 * (i - 8) + 7) }) & 1) << i);
        for (k, &v) in values.iter().enumerate() {
            let (w, x) = (values[(k + 1) % 6], values[(k + 2) % 6]);
            let (c, _) = checked(&code, &data, &|c| {
                fill_xmm(c);
                (c.xmm[2], c.xmm[3]) = v;
                (c.xmm[4], c.xmm[5]) = w;
                (c.xmm[16], c.xmm[17]) = x;
                (c.reg[RSI], c.reg[RAX], c.reg[RBX], c.reg[8]) = (DATA, u64::MAX, u64::MAX, u64::MAX);
            });
            assert_eq!((c.reg[RAX], c.reg[8], c.reg[RBX]), (mask(v), mask(w), mask(x)), "of {v:x?}");
        }
        let mut m = guest(&code, &data);
        let mut jit = Jit::new(false, 1).unwrap();
        let mut c = Cpu::new(CODE, DATA + 4096);
        c.reg[RSI] = DATA;
        assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall));
        assert_eq!(jit.stats.in_blocks, c.steps - 1);
    }

    #[test]
    fn a_return_address_has_one_landing_whichever_block_holds_its_call() {
        // mov ebx, 3; top: add edx, 1; call f; sub ebx, 1; jnz top; syscall
        // f: add esi, 2; ret
        // The block from the start and the block from `top` both hold the call: the
        // return address has one landing (R046), and it goes when the code does.
        let code = [0xbb, 3, 0, 0, 0, 0x83, 0xc2, 0x01, 0xe8, 0x07, 0, 0, 0, 0x83, 0xeb, 0x01, 0x75, 0xf3, 0x0f, 0x05, 0x83, 0xc6, 0x02, 0xc3];
        let (c, _) = checked(&code, &[], &|c| (c.reg[RDX], c.reg[RSI]) = (0, 0));
        assert_eq!((c.reg[RDX], c.reg[RSI], c.reg[RBX]), (3, 6, 0));
        let mut m = guest(&code, &[]);
        let mut jit = Jit::new(false, 1).unwrap();
        let mut c = Cpu::new(CODE, DATA + 4096);
        assert!(matches!(jit.run(&mut c, &mut m), Event::Syscall));
        assert_eq!((c.reg[RDX], c.reg[RSI]), (3, 6));
        assert_eq!(jit.stats.in_blocks, c.steps - 1);
        assert_eq!(jit.pads.keys().copied().collect::<Vec<_>>(), [CODE + 13]);
        // Where the table has the return address, it has the landing: not the block.
        let block = match jit.places[&(CODE + 13)] {
            Place::Block(id) => jit.blocks[id].code as u64,
            _ => panic!("no block at the return address"),
        };
        let place = jit.table[Jit::place(jit.table.len(), CODE + 13)];
        assert_eq!((place[0], place[1]), (CODE + 13, jit.pads[&(CODE + 13)]));
        assert_ne!(place[1], block);
        jit.guest_changed(CODE, CODE + 4096, &mut m);
        assert!(jit.pads.is_empty());
        assert_ne!(jit.table[Jit::place(jit.table.len(), CODE + 13)][0], CODE + 13);
    }

    /// R323: LOCK before ADD, OR, AND, SUB and XOR of memory is the host's one act,
    /// with the flags the instruction has without it.
    #[test]
    fn the_locked_arithmetic_of_memory_is_in_blocks() {
        // By RBX, of 32 and of 64 bits; by a constant of a byte and of four; at an
        // address with an index; relative to FS.
        let mut forms: Vec<Vec<u8>> = Vec::new();
        for op in [0x01u8, 0x09, 0x21, 0x29, 0x31] {
            forms.push(vec![0xf0, op, 0x1e]);
            forms.push(vec![0xf0, 0x48, op, 0x1e]);
            forms.push(vec![0xf0, op, 0x5c, 0x8e, 0x08]); // [rsi+rcx*4+8]
            forms.push(vec![0x64, 0xf0, 0x48, op, 0x1e]);
        }
        for field in [0u8, 1, 4, 5, 6] {
            forms.push(vec![0xf0, 0x83, field << 3 | 6, 0x85]);
            forms.push(vec![0xf0, 0x48, 0x83, field << 3 | 6, 0x7f]);
            forms.push(vec![0xf0, 0x81, field << 3 | 6, 0x01, 0x00, 0x00, 0x80]);
            forms.push(vec![0xf0, 0x48, 0x81, field << 3 | 0x46, 0x10, 0xff, 0xff, 0xff, 0x7f]); // [rsi+10h]
        }
        for form in &forms {
            let m = guest(&[&form[..], &pick(4)[..]].concat(), &[]);
            assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(4), "{form:02x?}");
        }
        let list: Vec<&[u8]> = forms.iter().map(|f| &f[..]).collect();
        for (held, by) in [(0u64, 0u64), (1, 2), (5, 5), (0x7fff_ffff, 1), (0x8000_0000, 0x8000_0000), (0xffff_ffff, 1), (0x7fff_ffff_ffff_ffff, 1), (1 << 63, 1 << 63), (u64::MAX, 1), (0x1234_5678_9abc_def0, 0xf0f0_f0f0_0f0f_0f0f)] {
            let data: Vec<u8> = (0..8).flat_map(|_| held.to_le_bytes()).collect();
            under_every_condition(&list, &data, &|c| {
                (c.reg[RBX], c.reg[RSI], c.reg[crate::cpu::RCX], c.fs_base) = (by, DATA, 2, 0x20);
                c.rflags |= 0x8c4;
            });
        }
        // What it leaves: lock sub [rsi], ebx; lock or qword [rsi+8], 40h; syscall.
        let (_, m) = checked(&[0xf0, 0x29, 0x1e, 0xf0, 0x48, 0x83, 0x4e, 0x08, 0x40, 0x0f, 0x05], &[7, 0, 0, 0, 0xaa, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0x80], &|c| (c.reg[RBX], c.reg[RSI]) = (9, DATA));
        assert_eq!((m.read_u64(DATA).unwrap(), m.read_u64(DATA + 8).unwrap()), (0xaa_ffff_fffe, 0x8000_0000_0000_0041));
        // Of 32 bits, the four bytes after are left, by a carry out and by the
        // register's upper half: lock add [rsi], ebx; lock or [rsi+8], ebx;
        // lock xor [rsi+16], ebx; syscall.
        let data = [0xff, 0xff, 0xff, 0xff, 0x55, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let (_, m) = checked(&[0xf0, 0x01, 0x1e, 0xf0, 0x09, 0x5e, 0x08, 0xf0, 0x31, 0x5e, 0x10, 0x0f, 0x05], &data, &|c| (c.reg[RBX], c.reg[RSI]) = (0xffff_ffff_0000_0001, DATA));
        assert_eq!((m.read_u64(DATA).unwrap(), m.read_u64(DATA + 8).unwrap(), m.read_u64(DATA + 16).unwrap()), (0x55_0000_0000, 3, 1));
    }

    /// R323: MOVS and STOS with no count are one turn of the repeated one's loop;
    /// with the direction flag set they are the interpreter's.
    #[test]
    fn a_move_or_a_store_of_a_string_without_a_count_is_in_its_block() {
        // cmp rax, rbx; the move or the store, twice: the flags are left.
        let forms: [&[u8]; 6] = [&[0xa4], &[0xa5], &[0x48, 0xa5], &[0xaa], &[0xab], &[0x48, 0xab]];
        let twice: Vec<Vec<u8>> = forms.iter().map(|f| [&[0x48, 0x39, 0xd8][..], f, f].concat()).collect();
        for code in &twice {
            let m = guest(&[&code[..], &pick(4)[..]].concat(), &[]);
            assert_eq!(translate(&m, CODE, false).map(|b| b.starts.len()), Some(6), "{code:02x?}");
        }
        let list: Vec<&[u8]> = twice.iter().map(|f| &f[..]).collect();
        let data: Vec<u8> = (0..255).collect();
        for (a, b) in [(1u64, 2u64), (2, 1), (5, 5), (0x8877_6655_4433_2211, 1 << 63)] {
            under_every_condition(&list, &data, &|c| {
                (c.reg[RAX], c.reg[RBX], c.reg[RSI], c.reg[crate::cpu::RDI]) = (a, b, DATA + 3, DATA + 100);
                c.rflags |= 0x8c4;
            });
        }
        // What it leaves: movsb; movsq; stosd; syscall.
        let (c, m) = checked(&[0xa4, 0x48, 0xa5, 0xab, 0x0f, 0x05], &data, &|c| (c.reg[RAX], c.reg[RSI], c.reg[crate::cpu::RDI]) = (0xdddd_cccc_bbbb_aaaa, DATA + 3, DATA + 100));
        assert_eq!((c.reg[RSI], c.reg[crate::cpu::RDI]), (DATA + 12, DATA + 113));
        let mut made = [0u8; 14];
        m.read_bytes(DATA + 100, &mut made).unwrap();
        assert_eq!(made, [3, 4, 5, 6, 7, 8, 9, 10, 11, 0xaa, 0xaa, 0xbb, 0xbb, 113]);
        // Going down (std is the interpreter's, and so then are these): as the
        // interpreter has it. std; movsb; stosq; syscall.
        let (c, _) = checked(&[0xfd, 0xa4, 0x48, 0xab, 0x90, 0x0f, 0x05], &data, &|c| (c.reg[RSI], c.reg[crate::cpu::RDI]) = (DATA + 50, DATA + 100));
        assert_eq!((c.reg[RSI], c.reg[crate::cpu::RDI]), (DATA + 49, DATA + 91));
        // A source that faults, and a destination: nothing is changed, and the stop
        // is the interpreter's.
        for (rsi, rdi) in [(0x90_0000u64, DATA), (DATA, 0x90_0000)] {
            for check in [true, false] {
                let set = |c: &mut Cpu| (c.reg[RSI], c.reg[crate::cpu::RDI]) = (rsi, rdi);
                // nop; movsb; syscall.
                let mut m = guest(&[0x90, 0xa4, 0x0f, 0x05], &data);
                let mut alone = Cpu::new(CODE, DATA + 4096);
                set(&mut alone);
                let stopped = loop {
                    match cpu::step(&mut alone, &mut m) {
                        Ok(Step::Next) => {}
                        Ok(_) => panic!("the interpreter ran it all"),
                        Err(stop) => break stop,
                    }
                };
                let mut jit = Jit::new(check, 1).unwrap();
                let mut c = Cpu::new(CODE, DATA + 4096);
                set(&mut c);
                let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("it went on") };
                assert_eq!(stop, stopped);
                assert_eq!(differs(&alone, &c, &[], &m), None);
            }
        }
    }

    /// R323: MOV of a byte register and a constant.
    #[test]
    fn a_constant_into_a_byte_register_is_in_its_block() {
        // mov al, 7fh; mov ah, 80h; mov bh, 1; mov sil, 2 (with REX); mov r8b, 3;
        // mov r15b, 0ffh; mov dl, 4; syscall.
        let code = [0xb0, 0x7f, 0xb4, 0x80, 0xb7, 0x01, 0x40, 0xb6, 0x02, 0x41, 0xb0, 0x03, 0x41, 0xb7, 0xff, 0xb2, 0x04, 0x0f, 0x05];
        assert_eq!(translate(&guest(&code, &[]), CODE, false).map(|b| b.starts.len()), Some(7));
        assert_eq!(translate(&guest(&code, &[]), CODE, true).map(|b| b.starts.len()), Some(7));
        let (c, _) = checked(&code, &[], &|c| {
            for r in [RAX, RBX, RSI, 8, 15, RDX] {
                c.reg[r] = 0x1111_2222_3333_4444;
            }
        });
        let rest = 0x1111_2222_3333_0000u64;
        assert_eq!((c.reg[RAX], c.reg[RBX], c.reg[RSI], c.reg[8], c.reg[15], c.reg[RDX]), (rest | 0x807f, rest | 0x0144, rest | 0x4402, rest | 0x4403, rest | 0x44ff, rest | 0x4404));
    }

    #[test]
    fn a_compare_and_swap_and_a_swap_with_memory_are_in_blocks() {
        // [lock] cmpxchg [rsi], rbx / ebx; sete dl; jc +3; add edx, 4; syscall:
        // equal and not, the accumulator below and above what memory holds.
        let values = [0u64, 1, 5, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, 0x1_0000_0005, 1 << 63, u64::MAX];
        let after = [0x0f, 0x94, 0xc2, 0x72, 0x03, 0x83, 0xc2, 0x04, 0x0f, 0x05];
        for (form, bits) in [(&[0xf0, 0x48, 0x0f, 0xb1, 0x1e][..], 64), (&[0x48, 0x0f, 0xb1, 0x1e], 64), (&[0xf0, 0x0f, 0xb1, 0x1e], 32), (&[0x0f, 0xb1, 0x1e], 32)] {
            let mask = if bits == 64 { u64::MAX } else { 0xffff_ffff };
            for &held in &values {
                for &expected in &values {
                    let code = [form, &after[..]].concat();
                    let (c, m) = checked(&code, &held.to_le_bytes(), &|c| {
                        (c.reg[RAX], c.reg[RBX], c.reg[RSI], c.reg[RDX]) = (expected, 0x1234_5678_9abc_def0, DATA, 0);
                    });
                    let same = held & mask == expected & mask;
                    let now = m.read_u64(DATA).unwrap();
                    if same {
                        assert_eq!((now & mask, now & !mask, c.reg[RAX]), (0x1234_5678_9abc_def0 & mask, held & !mask, expected));
                    } else {
                        assert_eq!((now, c.reg[RAX]), (held, if bits == 64 { held } else { held & mask }));
                    }
                    assert_eq!(c.reg[RDX] & 1, same as u64);
                    // All of it in blocks: the interpreter ran the SYSCALL only.
                    assert_eq!(c.steps, if c.reg[RDX] & 4 != 0 { 5 } else { 4 });
                }
            }
        }
        // xchg [rsi], rbx / ebx; add edx, 1; syscall: the flags are left, and a jump
        // after it reads those of the comparison before.
        //   cmp edx, 1; xchg ...; jb +3; add edx, 4; syscall
        for (form, bits) in [(&[0x48, 0x87, 0x1e][..], 64), (&[0x87, 0x1e], 32), (&[0xf0, 0x48, 0x87, 0x1e], 64)] {
            let mask = if bits == 64 { u64::MAX } else { 0xffff_ffff };
            for &held in &values {
                for below in [0u64, 2] {
                    let code = [&[0x83, 0xfa, 0x01][..], form, &[0x72, 0x03, 0x83, 0xc2, 0x04, 0x0f, 0x05]].concat();
                    let (c, m) = checked(&code, &held.to_le_bytes(), &|c| (c.reg[RBX], c.reg[RSI], c.reg[RDX]) = (0x1111_2222_3333_4444, DATA, below));
                    let now = m.read_u64(DATA).unwrap();
                    assert_eq!((now & mask, now & !mask, c.reg[RBX]), (0x1111_2222_3333_4444 & mask, held & !mask, held & mask));
                    assert_eq!(c.reg[RDX], if below == 0 { 0 } else { 6 });
                }
            }
        }
    }

    #[test]
    fn a_short_repeated_move_or_store_is_a_loop_in_its_block() {
        use crate::cpu::{RCX, RDI};
        let data: Vec<u8> = (0..4096u32).map(|i| (i * 7 + 1) as u8).collect();
        // rep movsq, movsd, movsb, stosq, stosd, stosb; then add edx, 1; syscall.
        let forms: [&[u8]; 6] = [&[0xf3, 0x48, 0xa5], &[0xf3, 0xa5], &[0xf3, 0xa4], &[0xf3, 0x48, 0xab], &[0xf3, 0xab], &[0xf3, 0xaa]];
        for form in forms {
            // None, one, a few, the most a block does, and what is the interpreter's;
            // to a place apart, and one byte on (each element's store is read by
            // the next but one's load).
            for count in [0u64, 1, 2, 5, 63, 64, 65, 200] {
                for to in [DATA + 2048, DATA + 1] {
                    let code = [form, &[0x83, 0xc2, 0x01, 0x0f, 0x05][..]].concat();
                    let set = |c: &mut Cpu| {
                        (c.reg[RAX], c.reg[RCX], c.reg[RSI], c.reg[RDI], c.reg[RDX]) = (0x0102_0304_0506_0708, count, DATA, to, 0);
                        // As a program is run: all of a repetition in one step.
                        c.rep_whole = true;
                    };
                    // (Where the two places overlap the interpreter goes an element
                    // at a time, and the checker passes such a block over: there
                    // the whole run is held to the interpreter's, not each block.)
                    let c = if to == DATA + 1 {
                        both(&mut Jit::new(false, 1).unwrap(), &mut guest(&code, &data), CODE, &set)
                    } else {
                        checked(&code, &data, &set).0
                    };
                    // (RCX is the SYSCALL's by now.)
                    let bytes: u64 = if form.contains(&0x48) { 8 } else if form[1] & 1 == 1 { 4 } else { 1 };
                    assert_eq!((c.reg[RDI], c.reg[RDX]), (to + count * bytes, 1));
                    // As the interpreter counts: one for each repetition, one for none.
                    assert_eq!(c.steps, count.max(1) + 2);
                }
            }
        }
        // The flags of a comparison before it are read by a jump after it, and
        // by what follows the jump (uvicorn's start met this):
        //   cmp qword [rbx], 0; rep movsb; jne +7; mov edx, 1; jmp +5; mov edx, 2;
        //   adc edx, 0; sete al; syscall
        let code = [0x48, 0x83, 0x3b, 0x00, 0xf3, 0xa4, 0x75, 0x07, 0xba, 1, 0, 0, 0, 0xeb, 0x05, 0xba, 2, 0, 0, 0, 0x83, 0xd2, 0x00, 0x0f, 0x94, 0xc0, 0x0f, 0x05];
        for count in [0u64, 3, 63, 64, 100] {
            for (held, way) in [(0u64, 1u64), (5, 2)] {
                let mut data = data.clone();
                data[3000..3008].copy_from_slice(&held.to_le_bytes());
                let (c, _) = checked(&code, &data, &|c| {
                    (c.reg[RBX], c.reg[RCX], c.reg[RSI], c.reg[RDI], c.reg[RDX]) = (DATA + 3000, count, DATA, DATA + 2048, 0);
                    c.rep_whole = true;
                });
                // (The comparison's carry is clear; SETE reads the ADC's flags.)
                assert_eq!((c.reg[RDX], c.reg[RAX] & 1), (way, 0), "{count} repetitions, {held} compared");
            }
        }
        // The same not checked block by block, where a record that nothing in the
        // block reads is left out: with too many repetitions for the block the
        // interpreter runs the jump, and must find the comparison's record.
        //   cmp qword [rbx], 0; rep movsb; jne +5; add edx, 1; syscall; add edx, 2; syscall
        // (Both ways write the flags over at once: nothing but the jump reads them.)
        let code = [0x48, 0x83, 0x3b, 0x00, 0xf3, 0xa4, 0x75, 0x05, 0x83, 0xc2, 0x01, 0x0f, 0x05, 0x83, 0xc2, 0x02, 0x0f, 0x05];
        for count in [3u64, 64, 100] {
            for (held, way) in [(0u64, 1u64), (5, 2)] {
                let mut data = data.clone();
                data[3000..3008].copy_from_slice(&held.to_le_bytes());
                let set = |c: &mut Cpu| {
                    (c.reg[RBX], c.reg[RCX], c.reg[RSI], c.reg[RDI], c.reg[RDX]) = (DATA + 3000, count, DATA, DATA + 2048, 0);
                    c.rep_whole = true;
                };
                let c = both(&mut Jit::new(false, 1).unwrap(), &mut guest(&code, &data), CODE, &set);
                assert_eq!(c.reg[RDX], way, "{count} repetitions, {held} compared");
            }
        }
        // Going down (std is the interpreter's, and so then is the move): as the
        // interpreter has it.
        //   std; rep movsb; add edx, 1; syscall
        let (c, _) = checked(&[0xfd, 0xf3, 0xa4, 0x83, 0xc2, 0x01, 0x0f, 0x05], &data, &|c| {
            (c.reg[RCX], c.reg[RSI], c.reg[RDI], c.reg[RDX]) = (5, DATA + 100, DATA + 200, 0);
            c.rep_whole = true;
        });
        assert_eq!((c.reg[RSI], c.reg[RDX]), (DATA + 95, 1));
        // A fault part of the way: what was done stays done, the registers say how
        // far, and the count of instructions is the interpreter's. (Where the
        // host's page is the guest's: on a larger one the host lets generated code
        // store past the guest's page, as it does for every store.)
        if guest(&[0x90], &[]).host_page() != 4096 {
            return;
        }
        //   add edx, 1; rep stosq (to the last 24 bytes of the page and beyond)
        let code = [0x83, 0xc2, 0x01, 0xf3, 0x48, 0xab, 0x0f, 0x05];
        let set = |c: &mut Cpu| {
            (c.reg[RAX], c.reg[RCX], c.reg[RDI], c.reg[RDX]) = (9, 10, DATA + 4096 - 24, 0);
            c.rep_whole = true;
        };
        let mut alone = Cpu::new(CODE, DATA + 4096);
        set(&mut alone);
        let mut m = guest(&code, &data);
        let stopped = loop {
            match cpu::step(&mut alone, &mut m) {
                Ok(_) => {}
                Err(stop) => break stop,
            }
        };
        let mut m = guest(&code, &data);
        let mut jit = Jit::new(false, 1).unwrap();
        let mut c = Cpu::new(CODE, DATA + 4096);
        set(&mut c);
        let Event::Stop(stop) = jit.run(&mut c, &mut m) else { panic!("no fault") };
        assert_eq!(format!("{stop:?}"), format!("{stopped:?}"));
        assert_eq!((c.reg[RCX], c.reg[RDI], c.rip, c.steps), (alone.reg[RCX], alone.reg[RDI], alone.rip, alone.steps));
        assert_eq!((c.reg[RCX], m.read_u64(DATA + 4096 - 8)), (7, Ok(9)));
        assert!(jit.stats.faults >= 1);
    }
}
