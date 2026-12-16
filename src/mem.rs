//! The memory of a program without a kernel (ADR 0008).
//!
//! One reservation of the host's address space, as large as the host gives, with no
//! access at first. The guest's address `g` is the host's `base + g`. What the guest
//! maps is made accessible inside it; everything else stays a fault of the host's.
//!
//! Two views of the same memory are kept:
//!
//! - the list of regions: what the guest mapped, to the guest's 4 KB page, each with
//!   its protection. The interpreter asks it before every access, so the interpreter is
//!   exact on any host (ADR 0010);
//! - the host's protection, which is what generated code will rely on. A host page is
//!   as open as the most open guest page in it, so on a host with 16 KB pages it is
//!   coarser than the list (ADR 0008, point B).

use std::cell::Cell;
use std::io;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The guest's page: x86's.
pub const PAGE: u64 = 4096;

/// How much is reserved on each side of the guest's memory and never mapped
/// (R146): translated code that does not check an address that is a checked
/// register and a displacement reaches no further than this past either end, and
/// faults there.
pub const GUARD: u64 = 4 << 20;

/// Protection bits, with Linux's values for `PROT_READ`, `PROT_WRITE`, `PROT_EXEC`.
pub const R: u8 = 1;
pub const W: u8 = 2;
pub const X: u8 = 4;
/// Not the guest's: the page holds code that has been translated (ADR 0008, point 3).
/// While it is set nothing may write the page, the host included, whatever `W` says.
pub const C: u8 = 8;

/// What an access was, for the fault it may end in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Fetch,
}

/// The fault a real CPU would raise: the first byte that could not be had.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub addr: u64,
    pub access: Access,
    /// The page is mapped and may be had, but the host has nothing there (a file's
    /// page beyond its end): SIGBUS, not SIGSEGV (R151).
    pub bus: bool,
}

impl Fault {
    pub fn at(addr: u64, access: Access) -> Fault {
        Fault { addr, access, bus: false }
    }
}

thread_local! {
    /// The signal and the host's address of the last access of r64m's own to the
    /// guest's memory that the host refused (R151): set by the handler of faults
    /// as it sends the thread on at `store_or_not`'s second ending.
    static HOST_REFUSED: Cell<(i32, usize)> = const { Cell::new((0, 0)) };
}

/// For the handler of faults (R151): what refused the copy it sends on.
pub fn note_refused(signal: i32, host: usize) {
    HOST_REFUSED.with(|r| r.set((signal, host)));
}

/// A run of the guest's pages mapped with one protection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub start: u64,
    pub end: u64,
    pub prot: u8,
}

/// Copies `len` bytes to `to` and answers 1; or, if the host refuses a store,
/// answers 0: the handler of faults sends the thread on at the routine's second
/// ending (`refused_store`). Some of the bytes may have been written by then.
///
/// By the widest stores that fit: thirty-two bytes at a time, then eight, four, two,
/// one. (Of a pair of vector registers each eight bytes at a multiple of eight are
/// one store as well: R293.) A
/// store of two, four or eight bytes is one store, as it is on x86, where another
/// thread reads the old value or the new and never some bytes of each. (R064: it
/// was a byte at a time. Go's runtime read a pointer that another thread was
/// setting to nothing, half of it gone, and wrote through it: its compiler was
/// stopped by that one start in several thousand.) Sixteen bytes are two stores of
/// eight: each half whole, which is what a pair of pointers moved at once needs.
#[unsafe(naked)]
unsafe extern "C" fn store_or_not(to: *mut u8, from: *const u8, len: usize) -> u64 {
    core::arch::naked_asm!(
        "2: cmp x2, #32",
        "b.lo 3f",
        "ldp q0, q1, [x1], #32",
        "stp q0, q1, [x0], #32",
        "sub x2, x2, #32",
        "b 2b",
        "3: cmp x2, #8",
        "b.lo 4f",
        "ldr x3, [x1], #8",
        "str x3, [x0], #8",
        "sub x2, x2, #8",
        "b 3b",
        "4: tbz x2, #2, 5f",
        "ldr w3, [x1], #4",
        "str w3, [x0], #4",
        "5: tbz x2, #1, 6f",
        "ldrh w3, [x1], #2",
        "strh w3, [x0], #2",
        "6: tbz x2, #0, 7f",
        "ldrb w3, [x1]",
        "strb w3, [x0]",
        "7: mov x0, #1",
        "ret",
        "mov x0, #0",
        "ret",
    )
}

/// How long `store_or_not` is up to its second ending: twenty-three instructions.
const STORE_OR_NOT: usize = 23 * 4;

/// Adds nothing to the byte at `at`, as one act (`ldaddb wzr, w3, [x0]`), and
/// answers 1; or 0 if the host refuses the store, as `store_or_not` does.
#[unsafe(naked)]
unsafe extern "C" fn may_store(at: *mut u8) -> u64 {
    core::arch::naked_asm!(".inst 0x383f0003", "mov x0, #1", "ret", "mov x0, #0", "ret")
}

/// Sixteen bytes compared and exchanged as one act: `caspal x0, x1, x2, x3, [x4]`,
/// which leaves in x0 and x1 what was there. (Written as its number: the assembler
/// is not told that the host has it, as it is not for `may_store`'s.)
#[cfg(target_arch = "aarch64")]
unsafe fn swap_pair(at: *mut u8, old: [u64; 2], new: [u64; 2]) -> [u64; 2] {
    let (mut low, mut high) = (old[0], old[1]);
    unsafe {
        core::arch::asm!(".inst 0x4860fc82", inout("x0") low, inout("x1") high, in("x2") new[0], in("x3") new[1], in("x4") at, options(nostack));
    }
    [low, high]
}

/// For the handler of faults: if the host's program counter is in one of the two
/// routines above, where the thread is to go on (the ending that answers 0).
pub fn refused_store(pc: usize) -> Option<usize> {
    let (copy, ask) = (store_or_not as *const () as usize, may_store as *const () as usize);
    if (copy..copy + STORE_OR_NOT).contains(&pc) {
        Some(copy + STORE_OR_NOT)
    } else if (ask..ask + 12).contains(&pc) {
        Some(ask + 12)
    } else {
        None
    }
}

#[derive(Debug)]
pub enum MapError {
    /// Not on a page, empty, or not inside the reservation (Linux's EINVAL or ENOMEM).
    Range,
    /// A change of protection over pages that are not all mapped (Linux's ENOMEM).
    NotMapped,
    /// The host refused. The list and the host may now disagree: not to be gone on from.
    Host(io::Error),
}

/// The list of regions as every thread of the process is to see it (ADR 0019): the
/// list itself, changed only by whoever holds it, and a number that goes up at each
/// change, by which a thread knows that its own copy is old.
struct Shared {
    regions: Mutex<Vec<Region>>,
    version: AtomicU64,
    /// How many stores any thread has made into host pages that hold guarded code:
    /// by this the others know to drop their blocks from such pages.
    guarded_writes: AtomicU64,
    /// Every thread of the process has the processor's own x86 order of memory (R035):
    /// plain loads and stores keep it, and nothing need be ordered by instructions.
    /// False until the first thread has asked and been given it; false for good once
    /// any thread is refused.
    x86_order: std::sync::atomic::AtomicU8,
}

/// `Shared::x86_order`: not asked yet, given to every thread so far, refused to one.
const NOT_ASKED: u8 = 0;
const GIVEN: u8 = 1;
const REFUSED: u8 = 2;

pub struct Mem {
    base: *mut u8,
    size: u64,
    host_page: u64,
    /// In order of address, none overlapping, neighbours of one protection joined.
    regions: Vec<Region>,
    /// For each kind of access, the two regions the last ones were found in, so that
    /// the next one nearby is not searched for (R005; two since R006: a program goes
    /// to and fro between its stack and its data). Emptied whenever the list changes.
    near: [[Cell<Region>; 2]; 3],
    /// While there is one, what every write through `write_bytes` wrote over: where,
    /// and the bytes that were there (for `--jit-check`, which runs the same
    /// instructions twice from the same memory).
    log: Option<Vec<(u64, Vec<u8>)>>,
    /// Once the process has a second thread: the list all of them share, and the
    /// number of the version this thread's copy (`regions`) was taken at.
    shared: Option<Arc<Shared>>,
    seen: u64,
    /// The process has mapped memory that other processes may write (a shared
    /// mapping that can be written, or a System V segment): R131. Never taken back.
    with_others: bool,
}

// The memory is the process's; a `Mem` is one thread's handle on it, and goes with
// that thread.
unsafe impl Send for Mem {}

/// A page of the guest's has been marked MADV_DONTFORK in this process (R152): a
/// child of fork then looks at what the host gave it (`after_fork`).
static DONT_FORK: AtomicBool = AtomicBool::new(false);

/// For `madvise`: a page has been marked MADV_DONTFORK.
pub fn note_dont_fork() {
    DONT_FORK.store(true, Ordering::Relaxed);
}

/// The ranges of the guest's memory a child of fork was not given, found by
/// `Mem::close_holes` without allocating.
#[cfg(target_os = "linux")]
pub struct Holes {
    list: [(u64, u64); 256],
    n: usize,
}

const NOWHERE: Region = Region { start: 0, end: 0, prot: 0 };

/// x86 has no page that can be written or run but not read: any mapping with a
/// protection can be read. A fetch needs `X` (the NX bit is on in every 64-bit Linux).
fn allows(prot: u8, access: Access) -> bool {
    match access {
        Access::Read => prot != 0,
        Access::Write => prot & (W | C) == W,
        Access::Fetch => prot & X != 0,
    }
}

/// The host never runs the guest's bytes, so it is asked for reading and writing only.
fn host_prot(prot: u8) -> libc::c_int {
    let mut p = libc::PROT_NONE;
    if prot != 0 {
        p |= libc::PROT_READ;
    }
    if prot & (W | C) == W {
        p |= libc::PROT_WRITE;
    }
    p
}

impl Mem {
    /// Reserves the guest's address space: 2^47 bytes if the host gives them (all that
    /// an x86 program can address), else the largest power of two it does give. On
    /// macOS no more than 2^40 is asked for: a reservation there costs time in
    /// proportion to its size (ADR 0013).
    pub fn reserve() -> io::Result<Mem> {
        let host_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let mut refused = io::Error::other("no size tried");
        let most = if cfg!(target_os = "macos") { 40 } else { 47 };
        for bits in (36..=most).rev() {
            let size = 1u64 << bits;
            let p = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    (size + 2 * GUARD) as usize,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
                    -1,
                    0,
                )
            };
            if p != libc::MAP_FAILED {
                return Ok(Mem {
                    base: unsafe { (p as *mut u8).add(GUARD as usize) },
                    size,
                    host_page,
                    regions: Vec::new(),
                    near: [const { [const { Cell::new(NOWHERE) }; 2] }; 3],
                    log: None,
                    shared: None,
                    seen: 0,
                    with_others: false,
                });
            }
            refused = io::Error::last_os_error();
        }
        Err(refused)
    }

    /// Where the guest's address 0 is in the host.
    pub fn base(&self) -> *mut u8 {
        self.base
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn host_page(&self) -> u64 {
        self.host_page
    }

    pub fn regions(&self) -> &[Region] {
        &self.regions
    }

    // ---- more than one thread ------------------------------------------------------

    /// Another handle on the same memory, for a new thread: from now on the list of
    /// regions is shared, and each handle holds a copy that it renews when the list
    /// has changed.
    pub fn view(&mut self) -> Mem {
        let shared = self.shared.get_or_insert_with(|| {
            Arc::new(Shared { regions: Mutex::new(self.regions.clone()), version: AtomicU64::new(1), guarded_writes: AtomicU64::new(0), x86_order: std::sync::atomic::AtomicU8::new(NOT_ASKED) })
        });
        if self.seen == 0 {
            self.seen = 1;
        }
        let shared = shared.clone();
        self.sync();
        Mem {
            base: self.base,
            size: self.size,
            host_page: self.host_page,
            regions: self.regions.clone(),
            near: [const { [const { Cell::new(NOWHERE) }; 2] }; 3],
            log: None,
            seen: self.seen,
            shared: Some(shared),
            with_others: self.with_others,
        }
    }

    /// In a child of fork, at once (R169): the guest's pages the host did not give
    /// it (marked MADV_DONTFORK, R152) are holes in the reservation, and the host's
    /// `mmap` looks from the top for room: the first thing r64m allocated in the
    /// child could be put there, and be wiped when the hole was closed (one run in
    /// twelve of `fork_advice` by the checked JIT, once the vDSO was in: the list of
    /// regions grew into the hole and was lost under r64m's feet). So the holes are
    /// found and closed before anything is allocated: each region of `list` (the
    /// list as it was at the fork) is asked of the host with `msync`, which says
    /// ENOMEM of a range with a page that is not mapped, and halved until the page;
    /// such a page is reserved again. What was closed is given back for
    /// `after_fork`, to take out of the list; past `Holes`'s room, a hole is closed
    /// and its pages left in the list (they read as zero then, not as a fault).
    #[cfg(target_os = "linux")]
    pub fn close_holes(&self, list: Option<&[Region]>) -> Holes {
        let mut holes = Holes { list: [(0, 0); 256], n: 0 };
        if !DONT_FORK.load(Ordering::Relaxed) {
            return holes;
        }
        let hp = self.host_page;
        for r in list.unwrap_or(&self.regions) {
            self.close_within(self.host_down(r.start), self.host_up(r.end), hp, &mut holes);
        }
        holes
    }

    #[cfg(target_os = "linux")]
    fn close_within(&self, start: u64, end: u64, hp: u64, holes: &mut Holes) {
        if start >= end || unsafe { libc::msync(self.host(start) as *mut libc::c_void, (end - start) as usize, libc::MS_ASYNC) } == 0 {
            return;
        }
        if end - start > hp {
            let middle = start + (end - start) / hp / 2 * hp;
            self.close_within(start, middle, hp, holes);
            self.close_within(middle, end, hp, holes);
            return;
        }
        let _ = self.host_fresh(start, end);
        let room = holes.list.len();
        match holes.list[..holes.n].last_mut() {
            Some(last) if last.1 == start => last.1 = end,
            _ if holes.n < room => {
                holes.list[holes.n] = (start, end);
                holes.n += 1;
            }
            _ => {}
        }
    }

    /// In a child of fork, once `close_holes` has closed them: the guest's pages the
    /// host did not give it are taken out of the list, which is the parent's.
    #[cfg(target_os = "linux")]
    pub fn after_fork(&mut self, holes: &Holes) {
        for &(a, b) in &holes.list[..holes.n] {
            let _ = self.unmap(a, b - a);
        }
    }

    /// Renews this thread's copy of the list if another thread has changed it. To be
    /// called between instructions: an instruction that is running keeps the list it
    /// began with.
    #[inline(always)]
    pub fn sync(&mut self) {
        if let Some(shared) = &self.shared {
            if shared.version.load(Ordering::Acquire) != self.seen {
                self.renew();
            }
        }
    }

    /// Has the process more than one thread's handle on this memory?
    pub fn is_shared(&self) -> bool {
        self.shared.is_some()
    }

    /// Must loads and stores be ordered by the instructions that make them: is the
    /// memory shared between threads that have not all the processor's own x86 order?
    #[inline(always)]
    pub fn must_order(&self) -> bool {
        self.shared.as_ref().is_some_and(|shared| shared.x86_order.load(Ordering::Relaxed) != GIVEN)
    }

    /// A thread of this memory asked for the processor's x86 order and says whether
    /// it was given. One refusal is for all: the memory is one.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn thread_has_x86_order(&self, given: bool) {
        if let Some(shared) = &self.shared {
            if !given {
                shared.x86_order.store(REFUSED, Ordering::Relaxed);
            } else {
                let _ = shared.x86_order.compare_exchange(NOT_ASKED, GIVEN, Ordering::Relaxed, Ordering::Relaxed);
            }
        }
    }

    /// How many stores into guarded code the threads of this memory have made; and
    /// one more of them, made by this thread. Nothing where there is one thread.
    #[inline(always)]
    pub fn guarded_writes(&self) -> u64 {
        self.shared.as_ref().map_or(0, |shared| shared.guarded_writes.load(Ordering::Acquire))
    }

    pub fn wrote_guarded(&self) -> u64 {
        self.shared.as_ref().map_or(0, |shared| shared.guarded_writes.fetch_add(1, Ordering::AcqRel) + 1)
    }

    /// After an access of the interpreter's to the guest's memory: where there are
    /// other threads, nothing of this thread's that comes after may be seen or see
    /// before it, which is more than x86 asks and so enough (ADR 0019, point D). The
    /// interpreter's accesses are few beside the blocks'.
    #[inline(always)]
    fn ordered(&self) {
        if self.must_order() {
            std::sync::atomic::fence(Ordering::SeqCst);
        }
    }

    /// The list all threads share, held: for `fork`, which must not copy the process
    /// while another thread is in the middle of changing the list (R064). Nothing
    /// where there is one thread.
    pub fn held(&self) -> Option<std::sync::MutexGuard<'_, Vec<Region>>> {
        self.shared.as_ref().map(|shared| shared.regions.lock().unwrap_or_else(|e| e.into_inner()))
    }

    #[cold]
    fn renew(&mut self) {
        let shared = self.shared.clone().expect("called for a shared list");
        let master = shared.regions.lock().unwrap_or_else(|e| e.into_inner());
        self.regions = master.clone();
        self.seen = shared.version.load(Ordering::Acquire);
        self.forget_near();
    }

    /// A change of the list: alone, or, where the list is shared, with the list held,
    /// made on its newest state, and given to the others when done.
    fn changing<T>(&mut self, change: impl FnOnce(&mut Mem) -> T) -> T {
        let Some(shared) = self.shared.clone() else {
            return change(self);
        };
        let mut master = shared.regions.lock().unwrap_or_else(|e| e.into_inner());
        if shared.version.load(Ordering::Acquire) != self.seen {
            self.regions = master.clone();
            self.forget_near();
        }
        let done = change(self);
        *master = self.regions.clone();
        self.seen = shared.version.fetch_add(1, Ordering::AcqRel) + 1;
        done
    }

    // ---- the guest's view: mapping -------------------------------------------------

    /// Maps `[start, start + len)` afresh: whatever was there is gone and the pages
    /// read as zero.
    pub fn map(&mut self, start: u64, len: u64, prot: u8) -> Result<(), MapError> {
        self.changing(|m| m.map_alone(start, len, prot))
    }

    /// Maps `[start, start + len)` as memory that is shared (R048): the host's own
    /// shared mapping put at the place, of the file `fd` from `offset`, or of no file
    /// (`None`). What is written is seen by every process that has the same mapping
    /// (a child made by `fork` among them) and reaches the file. Only where the
    /// host's page is the guest's: elsewhere a host page could hold part of a shared
    /// mapping and part of something else, and it is refused (`MapError::Range`).
    /// From then on the region is like any other: protected, unmapped and mapped
    /// over as the others are.
    pub fn map_shared(&mut self, start: u64, len: u64, prot: u8, file: Option<(i32, u64)>) -> Result<(), MapError> {
        self.changing(|m| m.map_host_alone(start, len, prot, file, libc::MAP_SHARED))?;
        if prot & W != 0 {
            self.with_others = true;
        }
        Ok(())
    }

    /// Memory that another process may write is in this one's from now on (a System
    /// V segment attached for writing): see `written_by_others`.
    pub fn note_written_by_others(&mut self) {
        self.with_others = true;
    }

    /// May another process write this one's memory (R131)? Then what a block reads
    /// may change between two runs of the same instructions, and `--jit-check`
    /// cannot hold the block to the interpreter. (A thread that maps such memory
    /// after others began is not seen by them: with threads the check is left out
    /// already.)
    pub fn written_by_others(&self) -> bool {
        self.with_others
    }

    /// Maps `[start, start + len)` as a private mapping of the file `fd` from
    /// `offset` (R053): the host's own, put at the place, so that the file's pages
    /// are the kernel's one copy until this process writes them, as they are for
    /// the same program on the real machine. What is written stays the process's.
    /// A page wholly past the file's end is there and faults when touched, as on
    /// Linux. Only where the host's page is the guest's (`MapError::Range` if not,
    /// with nothing changed: the caller then copies the file's bytes as before).
    pub fn map_file(&mut self, start: u64, len: u64, prot: u8, fd: i32, offset: u64) -> Result<(), MapError> {
        self.changing(|m| m.map_host_alone(start, len, prot, Some((fd, offset)), libc::MAP_PRIVATE))
    }

    fn map_host_alone(&mut self, start: u64, len: u64, prot: u8, file: Option<(i32, u64)>, kind: libc::c_int) -> Result<(), MapError> {
        let end = self.range(start, len)?;
        if self.host_page != PAGE {
            return Err(MapError::Range);
        }
        self.carve(start, end);
        let (flags, fd, offset) = match file {
            Some((fd, offset)) => (kind | libc::MAP_FIXED, fd, offset as libc::off_t),
            None => (kind | libc::MAP_ANON | libc::MAP_FIXED, -1, 0),
        };
        let p = unsafe { libc::mmap(self.host(start) as *mut libc::c_void, (end - start) as usize, libc::PROT_NONE, flags, fd, offset) };
        if p == libc::MAP_FAILED {
            // Nothing is there now: what was carved out is handed back as it is
            // when unmapped.
            let e = io::Error::last_os_error();
            self.host_sync(start, end).map_err(MapError::Host)?;
            return Err(MapError::Host(e));
        }
        self.insert(Region { start, end, prot });
        self.host_sync(start, end).map_err(MapError::Host)
    }

    /// Says that `[start, start + len)` is mapped with `prot`, the host having been
    /// given what is there by someone else (a System V segment attached at the
    /// place): the list is told, and the host's protection made what the list asks.
    pub fn adopt(&mut self, start: u64, len: u64, prot: u8, attach: impl FnOnce(*mut u8) -> io::Result<()>) -> Result<(), MapError> {
        self.changing(|m| {
            let end = m.range(start, len)?;
            if m.host_page != PAGE {
                return Err(MapError::Range);
            }
            m.carve(start, end);
            if let Err(e) = attach(m.host(start)) {
                m.host_sync(start, end).map_err(MapError::Host)?;
                return Err(MapError::Host(e));
            }
            m.insert(Region { start, end, prot });
            m.host_sync(start, end).map_err(MapError::Host)
        })
    }

    /// Unmaps `[start, start + len)`.
    pub fn unmap(&mut self, start: u64, len: u64) -> Result<(), MapError> {
        self.changing(|m| m.unmap_alone(start, len))
    }

    /// Changes the protection of `[start, start + len)`, all of which must be mapped.
    pub fn protect(&mut self, start: u64, len: u64, prot: u8) -> Result<(), MapError> {
        self.changing(|m| m.protect_alone(start, len, prot))
    }

    /// Says of the host pages that hold `[start, end)` that code from them has been
    /// translated (`on`), or that it no longer is.
    pub fn mark_code(&mut self, start: u64, end: u64, on: bool) -> Result<(), MapError> {
        self.changing(|m| m.mark_code_alone(start, end, on))
    }

    /// Maps `[start, start + len)` afresh, as `mmap` with `MAP_FIXED` and no file does:
    /// whatever was there is gone and the pages read as zero.
    fn map_alone(&mut self, start: u64, len: u64, prot: u8) -> Result<(), MapError> {
        let end = self.range(start, len)?;
        self.carve(start, end);

        // Host pages that lie wholly inside are taken afresh from the host. What is
        // left at either end shares a host page with a neighbour and is cleared by hand.
        let inner_start = self.host_up(start);
        let inner_end = self.host_down(end);
        if inner_start < inner_end {
            self.host_fresh(inner_start, inner_end).map_err(MapError::Host)?;
            self.host_clear(start, inner_start).map_err(MapError::Host)?;
            self.host_clear(inner_end, end).map_err(MapError::Host)?;
        } else {
            self.host_clear(start, end).map_err(MapError::Host)?;
        }

        self.insert(Region { start, end, prot });
        self.host_sync(start, end).map_err(MapError::Host)
    }

    /// Unmaps `[start, start + len)`. Pages that were not mapped are passed over, as
    /// `munmap` does.
    fn unmap_alone(&mut self, start: u64, len: u64) -> Result<(), MapError> {
        let end = self.range(start, len)?;
        self.carve(start, end);
        self.host_sync(start, end).map_err(MapError::Host)
    }

    /// Changes the protection of `[start, start + len)`, all of which must be mapped,
    /// as `mprotect` does. The contents stay.
    fn protect_alone(&mut self, start: u64, len: u64, prot: u8) -> Result<(), MapError> {
        let end = self.range(start, len)?;
        if self.walk(start, end, |_| true).is_some() {
            return Err(MapError::NotMapped);
        }
        // What is marked as holding translated code stays marked.
        let pieces: Vec<Region> = self
            .regions
            .iter()
            .filter(|r| r.start < end && start < r.end)
            .map(|r| Region { start: r.start.max(start), end: r.end.min(end), prot: prot | r.prot & C })
            .collect();
        self.carve(start, end);
        for r in pieces {
            self.insert(r);
        }
        self.host_sync(start, end).map_err(MapError::Host)
    }

    /// The end of a range the guest names, rounded up to a page; or what is wrong.
    fn range(&self, start: u64, len: u64) -> Result<u64, MapError> {
        if start % PAGE != 0 || len == 0 {
            return Err(MapError::Range);
        }
        let end = start
            .checked_add(len)
            .and_then(|e| e.checked_next_multiple_of(PAGE))
            .ok_or(MapError::Range)?;
        // Not the last page: translated code reaches one past the memory's end only
        // by an access that begins in that page (R143).
        if end > self.size - PAGE {
            return Err(MapError::Range);
        }
        Ok(end)
    }

    // ---- the guest's view: access ---------------------------------------------------

    /// Reads `N` bytes, or says which byte could not be read.
    #[inline(always)]
    pub fn read<const N: usize>(&self, addr: u64) -> Result<[u8; N], Fault> {
        let mut bytes = [0u8; N];
        self.read_bytes(addr, &mut bytes)?;
        Ok(bytes)
    }

    /// Writes `N` bytes, or writes none and says which byte could not be written.
    #[inline(always)]
    pub fn write<const N: usize>(&mut self, addr: u64, bytes: [u8; N]) -> Result<(), Fault> {
        self.write_bytes(addr, &bytes)
    }

    #[inline(always)]
    pub fn read_bytes(&self, addr: u64, into: &mut [u8]) -> Result<(), Fault> {
        self.copy_out(addr, into, Access::Read)
    }

    /// Reads bytes to be run: the pages must be executable.
    pub fn fetch(&self, addr: u64, into: &mut [u8]) -> Result<(), Fault> {
        self.copy_out(addr, into, Access::Fetch)
    }

    /// Where the bytes to be run at `addr` lie in the host, and how many of the
    /// fifteen an instruction may have are there to be run (fewer only where what can
    /// be run ends). They are to be read before the guest's memory is next changed.
    pub fn code_at(&self, addr: u64) -> (*const u8, usize) {
        let mut have = 15;
        while have > 0 && self.check(addr, have, Access::Fetch).is_err() {
            have -= 1;
        }
        // With none to be had the address may be anywhere, and is not turned into a
        // pointer inside the reservation.
        (if have == 0 { self.base } else { self.host(addr) }, have as usize)
    }

    #[inline(always)]
    pub fn write_bytes(&mut self, addr: u64, from: &[u8]) -> Result<(), Fault> {
        self.check(addr, from.len() as u64, Access::Write)?;
        if self.log.is_some() {
            self.note(addr, from.len());
        }
        if self.shared.is_some() {
            // A block's store before this one is a releasing one, which does not hold
            // back a plain store after it: the barrier does (R293). (A load needs
            // none: x86 lets it pass a store, and a block's loads hold it back.)
            self.ordered();
            self.store_shared(addr, from)?;
            self.ordered();
            return Ok(());
        }
        // The list allowed it, and the host is at least as open as the list; but a
        // page may have nothing there (R151), as `copy_out` says.
        if unsafe { store_or_not(self.host(addr), from.as_ptr(), from.len()) } == 0 {
            return Err(self.refused(addr, from.len(), Access::Write));
        }
        self.ordered();
        Ok(())
    }

    /// A store into memory that other threads have too. This thread's list allowed
    /// it; but another thread may since have marked the page as holding translated
    /// code, and then the host refuses the store (a thread of a JVM writes methods
    /// into pages another is running from, all the time: R047). So the store is one
    /// that can be refused: then the list is looked at again, and the answer is the
    /// list's, which the caller meets as it meets any store beside code. The barriers
    /// before and after are the caller's.
    #[cold]
    fn store_shared(&mut self, addr: u64, from: &[u8]) -> Result<(), Fault> {
        self.copy_shared(addr, from.as_ptr(), from.len())
    }

    /// `store_shared` from an address of the host's, which may be in the guest's
    /// memory too. (If it is the reading that the host refuses, the fault said is
    /// not the place's: `copy_up` goes by whether there was one.)
    fn copy_shared(&mut self, addr: u64, from: *const u8, len: usize) -> Result<(), Fault> {
        for _ in 0..3 {
            if unsafe { store_or_not(self.host(addr), from, len) } != 0 {
                return Ok(());
            }
            let refused = self.refused(addr, len, Access::Write);
            if refused.bus {
                return Err(refused);
            }
            self.renew();
            self.check(addr, len as u64, Access::Write)?;
        }
        Err(Fault::at(addr, Access::Write))
    }

    /// Writes the low `bits` of `new` at `addr` if what is there is still `old`, as
    /// one act that no other thread's store can fall into; says whether it was.
    /// (At an address that is not a multiple of the width: `swap_unaligned`.)
    pub fn swap_if(&mut self, addr: u64, bits: u32, old: u64, new: u64) -> Result<bool, Fault> {
        use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU8};
        let bytes = bits as usize / 8;
        self.check(addr, bytes as u64, Access::Write)?;
        if self.log.is_some() {
            self.note(addr, bytes);
        }
        if addr % bytes as u64 != 0 {
            return self.swap_unaligned(addr, bytes, old, new);
        }
        let at = self.host(addr);
        // Shared: the host is asked first whether it lets the place be written (an
        // addition of nothing, as one act), as `store_shared` asks. (Between the
        // asking and the exchange the page can still be marked: not closed.)
        if self.shared.is_some() && unsafe { may_store(at) } == 0 {
            self.renew();
            self.check(addr, bytes as u64, Access::Write)?;
            return Err(Fault::at(addr, Access::Write));
        }
        const ORDER: Ordering = Ordering::SeqCst;
        Ok(unsafe {
            match bits {
                8 => (*(at as *const AtomicU8)).compare_exchange(old as u8, new as u8, ORDER, ORDER).is_ok(),
                16 => (*(at as *const AtomicU16)).compare_exchange(old as u16, new as u16, ORDER, ORDER).is_ok(),
                32 => (*(at as *const AtomicU32)).compare_exchange(old as u32, new as u32, ORDER, ORDER).is_ok(),
                _ => (*(at as *const AtomicU64)).compare_exchange(old, new, ORDER, ORDER).is_ok(),
            }
        })
    }

    /// `swap_if` at an address that is not a multiple of the width (R265), which
    /// x86 does as one act all the same. Where the operand lies in one block of
    /// sixteen bytes at a multiple of sixteen, the block is compared and exchanged
    /// as one act, again if a byte beside the operand was changed between: no
    /// store falls into it and it falls into none. Where it lies across two
    /// blocks the host has no such act: it is compared and written with one lock
    /// of the process's held, one act among such operands and not against a store
    /// made otherwise.
    #[cold]
    fn swap_unaligned(&mut self, addr: u64, bytes: usize, old: u64, new: u64) -> Result<bool, Fault> {
        let (old, new) = (old.to_le_bytes(), new.to_le_bytes());
        let block = addr & !15;
        let off = (addr - block) as usize;
        if off + bytes <= 16 {
            let at = self.host(block);
            if self.shared.is_some() && unsafe { may_store(self.host(addr)) } == 0 {
                self.renew();
                self.check(addr, bytes as u64, Access::Write)?;
                return Err(Fault::at(addr, Access::Write));
            }
            loop {
                let mut held = unsafe { ptr::read_volatile(at as *const [u8; 16]) };
                let was = [u64::from_le_bytes(held[..8].try_into().unwrap()), u64::from_le_bytes(held[8..].try_into().unwrap())];
                if held[off..off + bytes] != old[..bytes] {
                    return Ok(false);
                }
                held[off..off + bytes].copy_from_slice(&new[..bytes]);
                let now = [u64::from_le_bytes(held[..8].try_into().unwrap()), u64::from_le_bytes(held[8..].try_into().unwrap())];
                if unsafe { swap_pair(at, was, now) } == was {
                    return Ok(true);
                }
            }
        }
        static ACROSS: AtomicBool = AtomicBool::new(false);
        while ACROSS.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            std::hint::spin_loop();
        }
        let mut held = [0u8; 8];
        let done = match self.read_bytes(addr, &mut held[..bytes]) {
            Err(fault) => Err(fault),
            Ok(()) if held[..bytes] != old[..bytes] => Ok(false),
            Ok(()) => self.write_bytes(addr, &new[..bytes]).map(|()| true),
        };
        ACROSS.store(false, Ordering::Release);
        done
    }

    /// The same for sixteen bytes at a multiple of sixteen (CMPXCHG16B, R108): writes
    /// `new` if what is there is still `old`, as one act, and gives back what was
    /// there, which is `old` if and only if it was written.
    pub fn swap_pair_if(&mut self, addr: u64, old: [u64; 2], new: [u64; 2]) -> Result<[u64; 2], Fault> {
        debug_assert!(addr % 16 == 0);
        self.check(addr, 16, Access::Write)?;
        if self.log.is_some() {
            self.note(addr, 16);
        }
        let at = self.host(addr);
        if self.shared.is_some() && unsafe { may_store(at) } == 0 {
            self.renew();
            self.check(addr, 16, Access::Write)?;
            return Err(Fault::at(addr, Access::Write));
        }
        Ok(unsafe { swap_pair(at, old, new) })
    }

    #[cold]
    fn note(&mut self, addr: u64, len: usize) {
        let mut old = vec![0u8; len];
        unsafe { ptr::copy_nonoverlapping(self.host(addr), old.as_mut_ptr(), len) };
        self.log.as_mut().unwrap().push((addr, old));
    }

    /// Begins to keep what writes write over. (`fill` and `copy_up` are not kept:
    /// whoever keeps a log has every repetition a step.)
    pub fn log_writes(&mut self) {
        self.log = Some(Vec::new());
    }

    /// Ends the keeping and puts back everything written since it began, the last
    /// first. Gives back where the writes were and what each wrote, in their order
    /// (so the last to a byte is what stood there at the end).
    pub fn undo_writes(&mut self) -> Vec<(u64, Vec<u8>)> {
        let log = self.log.take().unwrap_or_default();
        let mut written = Vec::with_capacity(log.len());
        for (addr, old) in log.iter().rev() {
            let mut new = vec![0u8; old.len()];
            unsafe {
                ptr::copy_nonoverlapping(self.host(*addr), new.as_mut_ptr(), old.len());
                ptr::copy_nonoverlapping(old.as_ptr(), self.host(*addr), old.len());
            }
            written.push((*addr, new));
        }
        written.reverse();
        written
    }

    /// Says of the host pages that hold `[start, end)` that code from them has been
    /// translated (`on`), or that it no longer is: while it is, nothing may write
    /// them. It is the host's page that is marked, since that is what the host can
    /// protect: on a host with 16 KB pages three more of the guest's go with each.
    fn mark_code_alone(&mut self, start: u64, end: u64, on: bool) -> Result<(), MapError> {
        let (start, end) = (self.host_down(start), self.host_up(end).min(self.size));
        let inside: Vec<Region> = self
            .regions
            .iter()
            .filter(|r| r.start < end && start < r.end)
            .map(|r| Region {
                start: r.start.max(start),
                end: r.end.min(end),
                prot: if on { r.prot | C } else { r.prot & !C },
            })
            .collect();
        for r in inside {
            self.carve(r.start, r.end);
            self.insert(r);
        }
        self.host_sync(start, end).map_err(MapError::Host)
    }

    /// May the guest write any of `[start, end)`? (By what it mapped and protected:
    /// the mark of translated code does not change the answer.)
    pub fn guest_may_write(&self, start: u64, end: u64) -> bool {
        // The list is in order: from the first region that ends after `start` (R087;
        // it was read whole for every block made).
        self.regions[self.first_ending_after(start)..].iter().take_while(|r| r.start < end).any(|r| r.prot & W != 0)
    }

    /// What is known of `addr`, in words (`--faults`): the region it lies in by
    /// this thread's copy of the list and by the list all threads share, with the
    /// versions of the two. A protection is said in bits: 1 read, 2 write, 4 run,
    /// and the mark of translated code above them.
    pub fn say(&self, addr: u64) -> String {
        let of = |regions: &[Region]| match regions.iter().find(|r| r.start <= addr && addr < r.end) {
            Some(r) => format!("{:#x}..{:#x} prot {:#x}", r.start, r.end, r.prot),
            None => "nothing".to_string(),
        };
        match &self.shared {
            Some(shared) => {
                let all = shared.regions.lock().unwrap_or_else(|e| e.into_inner());
                format!("this thread's list (version {}): {}; the shared list (version {}): {}", self.seen, of(&self.regions), shared.version.load(Ordering::Acquire), of(&all))
            }
            None => format!("the list: {}", of(&self.regions)),
        }
    }

    /// Does the page at `addr` hold translated code?
    pub fn is_code(&self, addr: u64) -> bool {
        self.regions.get(self.first_ending_after(addr)).is_some_and(|r| r.start <= addr && r.prot & C != 0)
    }

    /// The start and end of the host pages that hold `[start, end)`.
    pub fn host_pages(&self, start: u64, end: u64) -> (u64, u64) {
        (self.host_down(start), self.host_up(end))
    }

    /// Writes the low `bytes` bytes of `v`, `n` times over, from `addr` up: all of it or,
    /// if any of it cannot be written, none.
    pub fn fill(&mut self, addr: u64, v: u64, bytes: u64, n: u64) -> Result<(), Fault> {
        let len = n.checked_mul(bytes).unwrap_or(u64::MAX);
        self.check(addr, len, Access::Write)?;
        if self.shared.is_some() {
            // From a run of the value, by stores that can be refused, with a barrier
            // before the first and after the last: x86 promises no order among the
            // stores of one string instruction (R293; until then it was an element at
            // a time with a barrier after each). Refused part of the way, the caller
            // writes it all again an element at a time.
            let eight = match bytes {
                1 => v as u8 as u64 * 0x0101_0101_0101_0101,
                2 => v as u16 as u64 * 0x0001_0001_0001_0001,
                4 => v as u32 as u64 * 0x0000_0001_0000_0001,
                _ => v,
            };
            let run = [eight.to_le_bytes(); 512 / 8 + 1];
            let run = run.as_flattened();
            self.ordered();
            let head = (addr.wrapping_neg() % 8).min(len);
            self.store_shared(addr, &run[..head as usize])?;
            let mut done = head;
            while done < len {
                let now = (len - done).min(512);
                let from = (done % bytes) as usize;
                self.store_shared(addr + done, &run[from..from + now as usize])?;
                done += now;
            }
            self.ordered();
            return Ok(());
        }
        let at = self.host(addr);
        unsafe {
            match bytes {
                1 => ptr::write_bytes(at, v as u8, n as usize),
                2 => std::slice::from_raw_parts_mut(at as *mut [u8; 2], n as usize).fill((v as u16).to_le_bytes()),
                4 => std::slice::from_raw_parts_mut(at as *mut [u8; 4], n as usize).fill((v as u32).to_le_bytes()),
                _ => std::slice::from_raw_parts_mut(at as *mut [u8; 8], n as usize).fill(v.to_le_bytes()),
            }
        }
        Ok(())
    }

    /// Copies `len` bytes from `from` to `to` as a copy from the lowest address up
    /// does, which is what a forward `rep movs` does: all of it or none. `None` when
    /// the two overlap so that such a copy would read what it has itself written; the
    /// caller then goes an element at a time. Says how many bytes were copied: with
    /// other threads' hands on the memory the host may refuse a page that the list
    /// allows, and then it is those before, a multiple of 8 (R293).
    pub fn copy_up(&mut self, to: u64, from: u64, len: u64) -> Option<Result<u64, Fault>> {
        if to > from && to - from < len {
            return None;
        }
        if let Err(f) = self.check(from, len, Access::Read).and_then(|()| self.check(to, len, Access::Write)) {
            return Some(Err(f));
        }
        if self.shared.is_some() {
            // A piece at a time, straight from the one to the other, none so long that
            // it would write over what it reads: a piece refused part of the way can
            // then be begun again (R293). What lies before the target's next multiple
            // of 8 goes first, so that a pointer there is one store.
            let apart = if to < from { (from - to) & !7 } else { u64::MAX };
            if apart == 0 && len != 0 {
                return None;
            }
            self.ordered();
            let mut done = 0;
            while done < len {
                let now = (len - done).min(apart).min(1 << 16);
                let (at, source) = (to + done, self.host(from + done) as *const u8);
                let head = (at.wrapping_neg() % 8).min(now);
                let rest = unsafe { source.add(head as usize) };
                if self.copy_shared(at, source, head as usize).and_then(|()| self.copy_shared(at + head, rest, (now - head) as usize)).is_err() {
                    break;
                }
                done += now;
            }
            self.ordered();
            return Some(Ok(done));
        }
        unsafe { ptr::copy(self.host(from), self.host(to), len as usize) };
        Some(Ok(len))
    }

    /// The list allows it; and the host has the bytes, but where a file's mapping
    /// runs past the file's end, or a shared mapping past its memory's (R151): so
    /// the copy is one that can be refused, and is SIGBUS then.
    #[inline(always)]
    fn copy_out(&self, addr: u64, into: &mut [u8], access: Access) -> Result<(), Fault> {
        self.check(addr, into.len() as u64, access)?;
        if unsafe { store_or_not(into.as_mut_ptr(), self.host(addr), into.len()) } == 0 {
            return Err(self.refused(addr, into.len(), access));
        }
        self.ordered();
        Ok(())
    }

    /// The fault of an access of `len` bytes at `addr` that the host refused: at the
    /// byte it refused, SIGBUS where it was the host's (R151).
    #[cold]
    fn refused(&self, addr: u64, len: usize, access: Access) -> Fault {
        let (signal, host) = HOST_REFUSED.with(|r| r.get());
        let at = (host as u64).wrapping_sub(self.base as u64).clamp(addr, addr + len as u64 - 1);
        Fault { addr: at, access, bus: signal == libc::SIGBUS }
    }

    pub fn read_u8(&self, addr: u64) -> Result<u8, Fault> {
        self.read(addr).map(u8::from_le_bytes)
    }

    pub fn read_u16(&self, addr: u64) -> Result<u16, Fault> {
        self.read(addr).map(u16::from_le_bytes)
    }

    pub fn read_u32(&self, addr: u64) -> Result<u32, Fault> {
        self.read(addr).map(u32::from_le_bytes)
    }

    pub fn read_u64(&self, addr: u64) -> Result<u64, Fault> {
        self.read(addr).map(u64::from_le_bytes)
    }

    pub fn write_u8(&mut self, addr: u64, v: u8) -> Result<(), Fault> {
        self.write(addr, v.to_le_bytes())
    }

    pub fn write_u16(&mut self, addr: u64, v: u16) -> Result<(), Fault> {
        self.write(addr, v.to_le_bytes())
    }

    pub fn write_u32(&mut self, addr: u64, v: u32) -> Result<(), Fault> {
        self.write(addr, v.to_le_bytes())
    }

    pub fn write_u64(&mut self, addr: u64, v: u64) -> Result<(), Fault> {
        self.write(addr, v.to_le_bytes())
    }

    /// Is every byte of `[addr, addr + len)` mapped so as to allow `access`? If not,
    /// the fault names the first that is not. An access may run over several regions.
    #[inline(always)]
    pub fn check(&self, addr: u64, len: u64, access: Access) -> Result<(), Fault> {
        // Nearly always in one of the two regions the last accesses of this kind were in.
        for near in &self.near[access as usize] {
            let last = near.get();
            if addr >= last.start && addr < last.end && len <= last.end - addr {
                return Ok(());
            }
        }
        self.search(addr, len, access)
    }

    /// `check` when the access is not where the last one was.
    #[cold]
    fn search(&self, addr: u64, len: u64, access: Access) -> Result<(), Fault> {
        let near = &self.near[access as usize];
        // No region reaches past the reservation, so an end that would wrap is cut off
        // at the top and faults there like any other unmapped byte. (The last address
        // of all leaves nothing to cut to: it is refused here. R059: taken for an
        // access of no bytes it was allowed, and r64m read from before the guest's
        // memory and died of it, where the guest should have been told.)
        if len != 0 && addr == u64::MAX {
            return Err(Fault::at(addr, access));
        }
        let end = addr.saturating_add(len);
        if let Some(at) = self.walk(addr, end, |prot| allows(prot, access)) {
            return Err(Fault::at(at, access));
        }
        // Remembered if it lies in one region (a region found here allows the access),
        // in place of the one found longer ago.
        if let Some(r) = self.regions.get(self.first_ending_after(addr)) {
            if r.start <= addr && end <= r.end {
                near[1].set(near[0].get());
                near[0].set(*r);
            }
        }
        Ok(())
    }

    /// The first address in `[start, end)` that is unmapped or whose protection `ok`
    /// refuses.
    fn walk(&self, start: u64, end: u64, ok: impl Fn(u8) -> bool) -> Option<u64> {
        let mut at = start;
        let mut i = self.first_ending_after(at);
        while at < end {
            match self.regions.get(i) {
                Some(r) if r.start <= at && ok(r.prot) => {
                    at = r.end;
                    i += 1;
                }
                _ => return Some(at),
            }
        }
        None
    }

    #[inline(always)]
    fn host(&self, addr: u64) -> *mut u8 {
        // Callers have checked `addr` against the list, which lies inside the
        // reservation.
        unsafe { self.base.add(addr as usize) }
    }

    // ---- the list -------------------------------------------------------------------

    /// The index of the first region that ends after `addr`: the one that holds `addr`
    /// if any does, else the next one up.
    /// The highest room of `size` bytes in `[lo, hi)` that nothing is mapped in: where
    /// it begins (R095). The list is in order, and this thread's copy of it is to be
    /// up to date (`sync`).
    pub fn free_under(&self, lo: u64, hi: u64, size: u64) -> Option<u64> {
        let mut top = hi.min(self.size);
        for r in self.regions[..self.regions.partition_point(|r| r.start < top)].iter().rev() {
            let bottom = r.end.max(lo);
            if top >= bottom && top - bottom >= size {
                return Some(top - size);
            }
            top = top.min(r.start);
            if top <= lo {
                return None;
            }
        }
        (top > lo && top - lo >= size).then(|| top - size)
    }

    /// The lowest such room in `[lo, hi)`.
    pub fn free_above(&self, lo: u64, hi: u64, size: u64) -> Option<u64> {
        let hi = hi.min(self.size);
        let mut at = lo;
        for r in &self.regions[self.first_ending_after(lo)..] {
            if r.start >= hi {
                break;
            }
            if r.start > at && r.start - at >= size {
                return Some(at);
            }
            at = at.max(r.end);
        }
        (hi > at && hi - at >= size).then_some(at)
    }

    /// Whether anything is mapped in `[start, end)`.
    pub fn mapped_in(&self, start: u64, end: u64) -> bool {
        self.regions[self.first_ending_after(start)..].first().is_some_and(|r| r.start < end)
    }

    fn first_ending_after(&self, addr: u64) -> usize {
        self.regions.partition_point(|r| r.end <= addr)
    }

    /// Takes `[start, end)` out of the list, cutting the regions that reach into it.
    fn carve(&mut self, start: u64, end: u64) {
        self.forget_near();
        let mut kept = Vec::with_capacity(self.regions.len() + 1);
        for r in &self.regions {
            if r.end <= start || r.start >= end {
                kept.push(*r);
                continue;
            }
            if r.start < start {
                kept.push(Region { start: r.start, end: start, prot: r.prot });
            }
            if r.end > end {
                kept.push(Region { start: end, end: r.end, prot: r.prot });
            }
        }
        self.regions = kept;
    }

    /// Puts a region into a place that `carve` has emptied, and joins it to a neighbour
    /// that touches it with the same protection.
    fn insert(&mut self, new: Region) {
        self.forget_near();
        let mut i = self.first_ending_after(new.start);
        self.regions.insert(i, new);
        if i + 1 < self.regions.len() && self.joins(i) {
            self.regions[i].end = self.regions[i + 1].end;
            self.regions.remove(i + 1);
        }
        if i > 0 && self.joins(i - 1) {
            i -= 1;
            self.regions[i].end = self.regions[i + 1].end;
            self.regions.remove(i + 1);
        }
    }

    fn forget_near(&mut self) {
        for near in self.near.iter().flatten() {
            near.set(NOWHERE);
        }
    }

    fn joins(&self, i: usize) -> bool {
        let (a, b) = (self.regions[i], self.regions[i + 1]);
        a.end == b.start && a.prot == b.prot
    }

    // ---- the host's view ------------------------------------------------------------

    fn host_down(&self, addr: u64) -> u64 {
        addr & !(self.host_page - 1)
    }

    fn host_up(&self, addr: u64) -> u64 {
        self.host_down(addr + self.host_page - 1)
    }

    /// Hands host pages back and takes them again: no access, and zero when next read.
    fn host_fresh(&self, start: u64, end: u64) -> io::Result<()> {
        let p = unsafe {
            libc::mmap(
                self.host(start) as *mut libc::c_void,
                (end - start) as usize,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    fn host_protect(&self, start: u64, end: u64, prot: libc::c_int) -> io::Result<()> {
        let rc = unsafe {
            libc::mprotect(self.host(start) as *mut libc::c_void, (end - start) as usize, prot)
        };
        if rc != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Clears `[start, end)` where it cannot be taken afresh because its host pages are
    /// shared. The host pages are left open; the `host_sync` that follows closes them.
    fn host_clear(&self, start: u64, end: u64) -> io::Result<()> {
        if start >= end {
            return Ok(());
        }
        self.host_protect(
            self.host_down(start),
            self.host_up(end),
            libc::PROT_READ | libc::PROT_WRITE,
        )?;
        unsafe { ptr::write_bytes(self.host(start), 0, (end - start) as usize) };
        Ok(())
    }

    /// Makes the host's protection of every host page touching `[start, end)` what the
    /// list now asks: as open as the most open guest page in it, and handed back if no
    /// guest page is left in it.
    fn host_sync(&self, start: u64, end: u64) -> io::Result<()> {
        let hp = self.host_page;
        let end = self.host_up(end);
        let mut at = self.host_down(start);
        while at < end {
            let i = self.first_ending_after(at);
            // How far the same answer holds from `at`, and the answer: a protection, or
            // none because no guest page is there.
            let (to, prot) = match self.regions.get(i) {
                // A region covers this host page whole, and every one up to its last.
                Some(r) if r.start <= at && r.end >= at + hp => (self.host_down(r.end), Some(r.prot)),
                // A region begins or ends inside this host page: all that touch it count.
                Some(r) if r.start < at + hp => {
                    let mut all = 0;
                    for r in &self.regions[i..] {
                        if r.start >= at + hp {
                            break;
                        }
                        all |= r.prot;
                    }
                    (at + hp, Some(all))
                }
                // Nothing until a region further up, or nothing at all.
                Some(r) => (self.host_down(r.start), None),
                None => (end, None),
            };
            let to = to.min(end);
            match prot {
                Some(prot) => self.host_protect(at, to, host_prot(prot))?,
                None => self.host_fresh(at, to)?,
            }
            at = to;
        }
        Ok(())
    }
}

impl Drop for Mem {
    /// The reservation goes with the last handle on it, not with any one thread's.
    fn drop(&mut self) {
        if self.shared.as_ref().is_some_and(|shared| Arc::strong_count(shared) > 1) {
            return;
        }
        unsafe { libc::munmap(self.base.sub(GUARD as usize) as *mut libc::c_void, (self.size + 2 * GUARD) as usize) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RW: u8 = R | W;
    const RX: u8 = R | X;

    /// An address clear of anything else in these tests, on a host page of any size.
    const A: u64 = 0x40_0000;

    fn mem() -> Mem {
        Mem::reserve().expect("the host gives a reservation")
    }

    fn fault(addr: u64, access: Access) -> Fault {
        Fault::at(addr, access)
    }

    /// Does the host itself refuse a read (`write` false) or a write at `addr`? Asked
    /// of a child, which dies of it or does not.
    fn host_refuses(m: &Mem, addr: u64, write: bool) -> bool {
        let p = m.host(addr);
        unsafe {
            let pid = libc::fork();
            assert!(pid >= 0, "fork");
            if pid == 0 {
                // The child dies by the kernel's own doing and nothing else: no
                // handler of r64m's (another test may have put the JIT's in place
                // for the whole process), and no core of it taken, which is the
                // host's business and can take as long as the host likes (R058: on
                // the CI's runner, where a crash is piped to a program, two of
                // these tests once did not end in 24 minutes).
                #[cfg(target_os = "linux")]
                libc::prctl(libc::PR_SET_DUMPABLE, 0 as libc::c_ulong);
                libc::signal(libc::SIGSEGV, libc::SIG_DFL);
                libc::signal(libc::SIGBUS, libc::SIG_DFL);
                if write {
                    ptr::write_volatile(p, 1);
                } else {
                    ptr::read_volatile(p);
                }
                libc::_exit(0);
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
            libc::WIFSIGNALED(status)
        }
    }

    #[test]
    fn the_highest_addresses_are_refused_and_not_wrapped() {
        let mut m = mem();
        m.map(A, PAGE, RW).unwrap();
        for addr in [u64::MAX, u64::MAX - 1, u64::MAX - 7, 1 << 63, m.size(), m.size() - 1] {
            assert_eq!(m.read_u8(addr), Err(fault(addr, Access::Read)));
            assert_eq!(m.read_u64(addr), Err(fault(addr, Access::Read)));
            assert_eq!(m.write_u32(addr, 1), Err(fault(addr, Access::Write)));
        }
    }

    #[test]
    fn the_reservation_is_large_and_closed() {
        let m = mem();
        assert!(m.size() >= 1 << 36);
        assert!(m.host_page() == 4096 || m.host_page() == 16384);
        assert!(m.regions().is_empty());
        assert_eq!(m.read_u8(0), Err(fault(0, Access::Read)));
        assert_eq!(m.read_u64(A), Err(fault(A, Access::Read)));
        assert!(host_refuses(&m, A, false));
        assert!(host_refuses(&m, m.size() - 1, false));
    }

    #[test]
    fn what_is_mapped_reads_as_zero_and_keeps_what_is_written() {
        let mut m = mem();
        m.map(A, 2 * PAGE, RW).unwrap();
        assert_eq!(m.read_u64(A), Ok(0));
        assert_eq!(m.read_u64(A + 2 * PAGE - 8), Ok(0));
        m.write_u64(A + 8, 0x1122_3344_5566_7788).unwrap();
        assert_eq!(m.read_u64(A + 8), Ok(0x1122_3344_5566_7788));
        // Little-endian, as x86 is.
        assert_eq!(m.read_u8(A + 8), Ok(0x88));
        assert_eq!(m.read_u16(A + 9), Ok(0x6677));
        assert_eq!(m.read_u32(A + 12), Ok(0x1122_3344));
        m.write_u8(A, 0xab).unwrap();
        m.write_u16(A + 1, 0xcdef).unwrap();
        m.write_u32(A + 3, 0x0123_4567).unwrap();
        assert_eq!(m.read::<7>(A), Ok([0xab, 0xef, 0xcd, 0x67, 0x45, 0x23, 0x01]));
    }

    #[test]
    fn the_guests_address_is_the_hosts_base_plus_it() {
        let mut m = mem();
        m.map(A, PAGE, RW).unwrap();
        m.write_u32(A + 0x10, 0xdead_beef).unwrap();
        let there = unsafe { ptr::read_unaligned(m.base().add((A + 0x10) as usize) as *const u32) };
        assert_eq!(there, 0xdead_beef);
    }

    #[test]
    fn a_fault_names_the_first_byte_that_could_not_be_had() {
        let mut m = mem();
        m.map(A, PAGE, RW).unwrap();
        let top = A + PAGE;
        // The last byte is there; an access that runs off the end faults at the end.
        assert_eq!(m.read_u8(top - 1), Ok(0));
        assert_eq!(m.read_u64(top - 3), Err(fault(top, Access::Read)));
        assert_eq!(m.write_u64(top - 3, !0), Err(fault(top, Access::Write)));
        // And wrote nothing of it.
        assert_eq!(m.read::<3>(top - 3), Ok([0, 0, 0]));
        // One that begins below the mapping faults where it begins.
        assert_eq!(m.read_u32(A - 2), Err(fault(A - 2, Access::Read)));
        // Past the reservation, and at the top of all addresses, there is only a fault.
        assert_eq!(m.read_u8(m.size()), Err(fault(m.size(), Access::Read)));
        assert_eq!(m.read_u64(u64::MAX - 3), Err(fault(u64::MAX - 3, Access::Read)));
    }

    #[test]
    fn an_access_may_run_over_regions_that_touch() {
        let mut m = mem();
        m.map(A, PAGE, RW).unwrap();
        m.map(A + PAGE, PAGE, R).unwrap();
        assert_eq!(m.regions().len(), 2);
        m.write_u32(A + PAGE - 4, 0x0403_0201).unwrap();
        assert_eq!(m.read_u64(A + PAGE - 4), Ok(0x0403_0201));
        // A write stops at the page that may only be read.
        assert_eq!(m.write_u64(A + PAGE - 4, 0), Err(fault(A + PAGE, Access::Write)));
        assert_eq!(m.read_u32(A + PAGE - 4), Ok(0x0403_0201));
    }

    #[test]
    fn protection_is_x86s() {
        let mut m = mem();
        m.map(A, PAGE, RW).unwrap();
        m.write_bytes(A, &[0x90, 0xc3]).unwrap();
        let mut code = [0u8; 2];
        // Data is not run.
        assert_eq!(m.fetch(A, &mut code), Err(fault(A, Access::Fetch)));
        m.protect(A, PAGE, RX).unwrap();
        m.fetch(A, &mut code).unwrap();
        assert_eq!(code, [0x90, 0xc3]);
        assert_eq!(m.write_u8(A, 0), Err(fault(A, Access::Write)));
        // What can be written or run can be read, whatever was asked for.
        m.protect(A, PAGE, X).unwrap();
        assert_eq!(m.read_u8(A), Ok(0x90));
        m.protect(A, PAGE, W).unwrap();
        assert_eq!(m.read_u8(A), Ok(0x90));
        // Mapped with no protection: there, and closed.
        m.protect(A, PAGE, 0).unwrap();
        assert_eq!(m.read_u8(A), Err(fault(A, Access::Read)));
        assert_eq!(m.regions(), &[Region { start: A, end: A + PAGE, prot: 0 }]);
        // The contents stayed through all of it.
        m.protect(A, PAGE, R).unwrap();
        assert_eq!(m.read_u16(A), Ok(0xc390));
    }

    #[test]
    fn the_list_is_cut_and_joined() {
        let mut m = mem();
        m.map(A, 8 * PAGE, RW).unwrap();
        assert_eq!(m.regions(), &[Region { start: A, end: A + 8 * PAGE, prot: RW }]);
        // A change in the middle makes three.
        m.protect(A + 2 * PAGE, 2 * PAGE, R).unwrap();
        assert_eq!(
            m.regions(),
            &[
                Region { start: A, end: A + 2 * PAGE, prot: RW },
                Region { start: A + 2 * PAGE, end: A + 4 * PAGE, prot: R },
                Region { start: A + 4 * PAGE, end: A + 8 * PAGE, prot: RW },
            ]
        );
        // Changing it back makes one again.
        m.protect(A + 2 * PAGE, 2 * PAGE, RW).unwrap();
        assert_eq!(m.regions(), &[Region { start: A, end: A + 8 * PAGE, prot: RW }]);
        // A hole in the middle makes two; a length is rounded up to a page.
        m.unmap(A + 3 * PAGE, 1).unwrap();
        assert_eq!(
            m.regions(),
            &[
                Region { start: A, end: A + 3 * PAGE, prot: RW },
                Region { start: A + 4 * PAGE, end: A + 8 * PAGE, prot: RW },
            ]
        );
        assert_eq!(m.read_u8(A + 3 * PAGE), Err(fault(A + 3 * PAGE, Access::Read)));
        // A change of protection over a hole is refused, and changes nothing.
        assert!(matches!(m.protect(A, 8 * PAGE, R), Err(MapError::NotMapped)));
        assert_eq!(m.regions().len(), 2);
        // Unmapping what is not mapped is not an error.
        m.unmap(A + 3 * PAGE, PAGE).unwrap();
        m.unmap(A, 8 * PAGE).unwrap();
        assert!(m.regions().is_empty());
    }

    #[test]
    fn a_range_must_be_on_a_page_and_inside() {
        let mut m = mem();
        assert!(matches!(m.map(A + 1, PAGE, RW), Err(MapError::Range)));
        assert!(matches!(m.map(A, 0, RW), Err(MapError::Range)));
        assert!(matches!(m.map(m.size(), PAGE, RW), Err(MapError::Range)));
        assert!(matches!(m.map(m.size() - PAGE, 2 * PAGE, RW), Err(MapError::Range)));
        assert!(matches!(m.map(m.size() - PAGE, PAGE, RW), Err(MapError::Range)));
        assert!(matches!(m.map(A, u64::MAX, RW), Err(MapError::Range)));
        assert!(m.regions().is_empty());
        // The first page is inside, and the one before the last; the last is never
        // mapped (R143).
        m.map(0, PAGE, RW).unwrap();
        m.map(m.size() - 2 * PAGE, PAGE, RW).unwrap();
        m.write_u8(0, 1).unwrap();
        m.write_u8(m.size() - PAGE - 1, 2).unwrap();
        assert_eq!(m.read_u8(m.size() - PAGE - 1), Ok(2));
    }

    #[test]
    fn mapping_again_gives_zero_and_leaves_the_neighbours() {
        let mut m = mem();
        // Sixteen guest pages: on any host, some host pages lie wholly inside the middle
        // eight and, on a host with 16 KB pages, the odd offsets below share one.
        m.map(A, 16 * PAGE, RW).unwrap();
        for page in 0..16 {
            m.write_u64(A + page * PAGE, 0x1000 + page).unwrap();
            m.write_u64(A + page * PAGE + PAGE - 8, 0x2000 + page).unwrap();
        }
        // Over the middle, beginning and ending off a 16 KB boundary.
        m.map(A + 3 * PAGE, 10 * PAGE, RW).unwrap();
        for page in 0..16 {
            let (first, last) = if (3..13).contains(&page) {
                (0, 0)
            } else {
                (0x1000 + page, 0x2000 + page)
            };
            assert_eq!(m.read_u64(A + page * PAGE), Ok(first), "page {page}");
            assert_eq!(m.read_u64(A + page * PAGE + PAGE - 8), Ok(last), "page {page}");
        }
        // One guest page alone, unmapped and mapped again.
        m.write_u64(A + 5 * PAGE, 7).unwrap();
        m.unmap(A + 5 * PAGE, PAGE).unwrap();
        m.write_u64(A + 4 * PAGE, 8).unwrap();
        m.map(A + 5 * PAGE, PAGE, RW).unwrap();
        assert_eq!(m.read_u64(A + 5 * PAGE), Ok(0));
        assert_eq!(m.read_u64(A + 4 * PAGE), Ok(8));
    }

    #[test]
    fn a_fill_writes_all_of_it_or_none() {
        let mut m = mem();
        m.map(A, 2 * PAGE, RW).unwrap();
        m.fill(A + 3, 0xab, 1, 5).unwrap();
        assert_eq!(m.read::<10>(A), Ok([0, 0, 0, 0xab, 0xab, 0xab, 0xab, 0xab, 0, 0]));
        // Wider elements, off their own boundary, low byte first; only the low bytes of
        // the value count.
        m.fill(A + 17, 0x9911_2233, 2, 3).unwrap();
        assert_eq!(m.read::<8>(A + 16), Ok([0, 0x33, 0x22, 0x33, 0x22, 0x33, 0x22, 0]));
        m.fill(A + 33, 0x55_1122_3344, 4, 2).unwrap();
        assert_eq!(m.read::<10>(A + 32), Ok([0, 0x44, 0x33, 0x22, 0x11, 0x44, 0x33, 0x22, 0x11, 0]));
        m.fill(A + 65, 0x0102_0304_0506_0708, 8, 2).unwrap();
        assert_eq!(m.read_u64(A + 65), Ok(0x0102_0304_0506_0708));
        assert_eq!(m.read_u64(A + 73), Ok(0x0102_0304_0506_0708));
        assert_eq!(m.read_u8(A + 81), Ok(0));
        // Up to the last byte that is mapped; one more and nothing is written.
        let top = A + 2 * PAGE;
        m.fill(top - 16, 0x77, 8, 2).unwrap();
        assert_eq!(m.fill(top - 16, 0x88, 8, 3), Err(fault(top, Access::Write)));
        assert_eq!(m.read_u64(top - 8), Ok(0x77));
        // A count that no memory could hold is a fault, not a wrapped length.
        assert_eq!(m.fill(A, 0, 8, u64::MAX), Err(fault(top, Access::Write)));
        m.fill(A, 1, 8, 0).unwrap();
    }

    /// Memory that a second thread has (R293): whole fills and copies of every length
    /// about the sizes they are made by, from and to every place within eight bytes,
    /// write what one element after another would and nothing beside it.
    #[test]
    fn fills_and_copies_of_shared_memory_are_whole_and_no_more() {
        let mut m = mem();
        m.map(A, 4 * PAGE, RW).unwrap();
        let _second = m.view();
        assert!(m.is_shared());
        let source: Vec<u8> = (0..2 * PAGE).map(|i| (i % 251) as u8 + 1).collect();
        m.write_bytes(A, &source).unwrap();
        let (to, room) = (A + 2 * PAGE, 1200usize);
        let clear = vec![0u8; room];
        let mut got = vec![0u8; room];
        for at in 0..8usize {
            for len in (0..80).chain([511, 512, 513, 519, 520, 521, 1024, 1031]) {
                for off in [0, 1, 4, 7] {
                    m.write_bytes(to, &clear).unwrap();
                    assert_eq!(m.copy_up(to + at as u64, A + off as u64, len as u64), Some(Ok(len as u64)));
                    m.read_bytes(to, &mut got).unwrap();
                    let mut want = clear.clone();
                    want[at..at + len].copy_from_slice(&source[off..off + len]);
                    assert!(got == want, "a copy of {len} from {off} to {at}");
                }
                for bytes in [1usize, 2, 4, 8] {
                    let value = 0x8877_6655_4433_2211u64;
                    let n = len / bytes;
                    m.write_bytes(to, &clear).unwrap();
                    m.fill(to + at as u64, value, bytes as u64, n as u64).unwrap();
                    m.read_bytes(to, &mut got).unwrap();
                    let mut want = clear.clone();
                    for i in 0..n * bytes {
                        want[at + i] = value.to_le_bytes()[i % bytes];
                    }
                    assert!(got == want, "{n} of {bytes} bytes at {at}");
                }
            }
        }
        // Downward over itself, by less than is written at a time; by less than eight
        // it is not made.
        assert_eq!(m.copy_up(A + 3, A + 16, 100), Some(Ok(100)));
        let mut got = [0u8; 100];
        m.read_bytes(A + 3, &mut got).unwrap();
        assert_eq!(got, source[16..116]);
        assert!(m.copy_up(A + 3, A + 10, 100).is_none());
        assert!(m.copy_up(A + 9, A + 8, 100).is_none());
        // Not all there: nothing written.
        let top = A + 4 * PAGE;
        m.write_bytes(top - 8, &[7; 8]).unwrap();
        assert_eq!(m.fill(top - 8, 0, 8, 2), Err(fault(top, Access::Write)));
        assert_eq!(m.copy_up(top - 8, A, 16), Some(Err(fault(top, Access::Write))));
        assert_eq!(m.read_u64(top - 8), Ok(0x0707_0707_0707_0707));
    }

    /// A store of every size that the host refuses, another thread having marked the
    /// page since this one's list was copied, is a fault (`store_or_not`'s second
    /// ending is reached from each of its stores).
    #[test]
    fn a_store_of_any_size_refused_by_the_host_is_a_fault() {
        crate::jit::handle_faults().unwrap();
        let mut m = mem();
        let hp = m.host_page();
        let sizes = [1usize, 2, 4, 8, 32];
        m.map(A, sizes.len() as u64 * hp, RW).unwrap();
        let mut other = m.view();
        for (i, size) in sizes.into_iter().enumerate() {
            let at = A + i as u64 * hp;
            m.write_bytes(at, &[1; 32][..size]).unwrap();
            other.mark_code(at, at + 1, true).unwrap();
            // (macOS refuses such a store by SIGBUS, Linux by SIGSEGV.)
            let refused = m.write_bytes(at, &[2; 32][..size]);
            assert!(matches!(refused, Err(f) if f.addr == at && f.access == Access::Write), "{size}: {refused:?}");
            assert_eq!(m.read_u8(at), Ok(1));
        }
    }

    #[test]
    fn a_copy_up_is_a_forward_copy_or_is_not_made() {
        let mut m = mem();
        m.map(A, 2 * PAGE, RW).unwrap();
        m.write_bytes(A, b"abcdefgh").unwrap();
        // Apart, and downward over itself: as a copy from the lowest byte up gives.
        assert!(matches!(m.copy_up(A + 100, A, 8), Some(Ok(8))));
        assert_eq!(m.read::<8>(A + 100), Ok(*b"abcdefgh"));
        assert!(matches!(m.copy_up(A + 98, A + 100, 8), Some(Ok(8))));
        assert_eq!(m.read::<10>(A + 98), Ok(*b"abcdefghgh"));
        // Touching is not overlapping.
        assert!(matches!(m.copy_up(A + 8, A, 8), Some(Ok(8))));
        assert_eq!(m.read::<16>(A), Ok(*b"abcdefghabcdefgh"));
        // Upward over itself, such a copy would read what it wrote: not made.
        assert!(m.copy_up(A + 1, A, 8).is_none());
        assert!(m.copy_up(A + 7, A, 8).is_none());
        assert_eq!(m.read::<16>(A), Ok(*b"abcdefghabcdefgh"));
        // A source or a target that is not all there: a fault and nothing copied.
        let top = A + 2 * PAGE;
        assert_eq!(m.copy_up(A + 200, top - 4, 8), Some(Err(fault(top, Access::Read))));
        assert_eq!(m.copy_up(top - 4, A, 8), Some(Err(fault(top, Access::Write))));
        assert_eq!(m.read_u32(top - 4), Ok(0));
        m.protect(A + PAGE, PAGE, R).unwrap();
        assert_eq!(m.copy_up(A + PAGE, A, 8), Some(Err(fault(A + PAGE, Access::Write))));
    }

    #[test]
    fn what_is_remembered_of_the_last_accesses_does_not_outlive_a_change() {
        let mut m = mem();
        m.map(A, PAGE, RW).unwrap();
        m.map(A + 4 * PAGE, PAGE, RW).unwrap();
        // To and fro between two regions, then a third: each is found.
        m.map(A + 8 * PAGE, PAGE, RW).unwrap();
        for at in [A, A + 4 * PAGE, A, A + 8 * PAGE, A + 4 * PAGE, A] {
            m.write_u64(at, at).unwrap();
            assert_eq!(m.read_u64(at), Ok(at));
        }
        // What was just read and written is then closed, cut, and taken away.
        m.protect(A, PAGE, R).unwrap();
        assert_eq!(m.write_u8(A, 1), Err(fault(A, Access::Write)));
        assert_eq!(m.read_u64(A), Ok(A));
        m.protect(A, PAGE, 0).unwrap();
        assert_eq!(m.read_u8(A), Err(fault(A, Access::Read)));
        m.read_u8(A + 4 * PAGE).unwrap();
        m.unmap(A + 4 * PAGE, PAGE).unwrap();
        assert_eq!(m.read_u8(A + 4 * PAGE), Err(fault(A + 4 * PAGE, Access::Read)));
        // An access that begins in a remembered region and runs out of it is not let by.
        m.read_u8(A + 8 * PAGE).unwrap();
        assert_eq!(m.read_u64(A + 9 * PAGE - 4), Err(fault(A + 9 * PAGE, Access::Read)));
        // Code likewise.
        m.map(A + 12 * PAGE, PAGE, R | X).unwrap();
        assert_eq!(m.code_at(A + 12 * PAGE).1, 15);
        assert_eq!(m.code_at(A + 13 * PAGE - 3).1, 3);
        m.protect(A + 12 * PAGE, PAGE, R).unwrap();
        assert_eq!(m.code_at(A + 12 * PAGE).1, 0);
    }

    #[test]
    fn a_page_with_translated_code_is_written_by_no_one() {
        let mut m = mem();
        let hp = m.host_page();
        m.map(A, 2 * hp, RW).unwrap();
        m.map(A + 2 * hp, hp, RX).unwrap();
        m.write_u64(A + 8, 5).unwrap();
        // Marked from the middle of the first host page to the middle of the third:
        // whole host pages are.
        assert!(m.guest_may_write(A, A + 1) && m.guest_may_write(A + 2 * hp - 1, A + 3 * hp));
        assert!(!m.guest_may_write(A + 2 * hp, A + 3 * hp) && !m.guest_may_write(A + 3 * hp, A + 4 * hp));
        m.mark_code(A + hp - 1, A + 2 * hp + 1, true).unwrap();
        // (The mark does not change what the guest may do.)
        assert!(m.guest_may_write(A, A + 1) && !m.guest_may_write(A + 2 * hp, A + 3 * hp));
        assert!(m.is_code(A) && m.is_code(A + hp) && m.is_code(A + 3 * hp - 1));
        assert!(!m.is_code(A + 3 * hp) && !m.is_code(A - 1));
        // Read and run as before, written by neither the interpreter nor the host.
        assert_eq!(m.read_u64(A + 8), Ok(5));
        assert_eq!(m.code_at(A + 2 * hp).1, 15);
        assert_eq!(m.write_u64(A + 8, 6), Err(fault(A + 8, Access::Write)));
        assert_eq!(m.fill(A, 0, 8, 1), Err(fault(A, Access::Write)));
        assert!(host_refuses(&m, A + 8, true));
        assert!(!host_refuses(&m, A + 8, false));
        // A change of protection by the guest does not take the mark off.
        m.protect(A, hp, RW).unwrap();
        assert!(m.is_code(A));
        assert_eq!(m.write_u64(A + 8, 6), Err(fault(A + 8, Access::Write)));
        // Unmarked, it is what it was: the guest's protection, the contents.
        m.mark_code(A, A + 3 * hp, false).unwrap();
        assert!(!m.is_code(A) && !m.is_code(A + 2 * hp));
        m.write_u64(A + 8, 6).unwrap();
        assert!(!host_refuses(&m, A + 8, true));
        assert_eq!(m.write_u8(A + 2 * hp, 0), Err(fault(A + 2 * hp, Access::Write)));
        assert_eq!(m.regions(), &[
            Region { start: A, end: A + 2 * hp, prot: RW },
            Region { start: A + 2 * hp, end: A + 3 * hp, prot: RX },
        ]);
        // A mark over a hole marks what is there.
        m.unmap(A + hp, hp).unwrap();
        m.mark_code(A, A + 3 * hp, true).unwrap();
        assert!(m.is_code(A) && !m.is_code(A + hp) && m.is_code(A + 2 * hp));
    }

    #[test]
    fn writes_that_are_kept_can_be_put_back() {
        let mut m = mem();
        m.map(A, PAGE, RW).unwrap();
        m.write_bytes(A, b"abcdefgh").unwrap();
        m.log_writes();
        m.write_u16(A + 2, 0x5a59).unwrap();
        m.write_u8(A + 3, b'!').unwrap();
        m.write_u32(A + 100, 7).unwrap();
        assert_eq!(m.read::<8>(A), Ok(*b"abY!efgh"));
        let written = m.undo_writes();
        // Everything as it was, and what each write wrote, in their order: the first as
        // it was written, before the second wrote over half of it.
        assert_eq!(m.read::<8>(A), Ok(*b"abcdefgh"));
        assert_eq!(m.read_u32(A + 100), Ok(0));
        assert_eq!(written, vec![(A + 2, b"YZ".to_vec()), (A + 3, b"!".to_vec()), (A + 100, vec![7, 0, 0, 0])]);
        // Nothing is kept after.
        m.write_u8(A, b'z').unwrap();
        assert!(m.undo_writes().is_empty());
        assert_eq!(m.read_u8(A), Ok(b'z'));
    }

    #[test]
    fn the_host_is_as_open_as_the_list_to_the_host_page() {
        let mut m = mem();
        let hp = m.host_page();
        // Three host pages: one to write, one to read only, one mapped and closed.
        m.map(A, hp, RW).unwrap();
        m.map(A + hp, hp, R).unwrap();
        m.map(A + 2 * hp, hp, 0).unwrap();
        assert!(!host_refuses(&m, A, true));
        assert!(!host_refuses(&m, A + hp, false));
        assert!(host_refuses(&m, A + hp, true));
        assert!(host_refuses(&m, A + 2 * hp, false));
        // Code can be read by the host and is not written by it.
        m.protect(A, hp, RX).unwrap();
        assert!(!host_refuses(&m, A, false));
        assert!(host_refuses(&m, A, true));
        // Unmapped, the host closes it again.
        m.unmap(A + hp, hp).unwrap();
        assert!(host_refuses(&m, A + hp, false));
    }

    #[test]
    fn a_host_page_shared_is_as_open_as_its_most_open_guest_page() {
        let mut m = mem();
        let hp = m.host_page();
        if hp == PAGE {
            // Nothing is shared on a host with the guest's page.
            return;
        }
        // The first guest page of a host page to write, the second closed.
        m.map(A, PAGE, RW).unwrap();
        m.map(A + PAGE, PAGE, 0).unwrap();
        // The list is exact.
        assert_eq!(m.read_u8(A + PAGE), Err(fault(A + PAGE, Access::Read)));
        assert_eq!(m.read_u8(A + 2 * PAGE), Err(fault(A + 2 * PAGE, Access::Read)));
        // The host is not (ADR 0008, point B): the whole host page is open.
        assert!(!host_refuses(&m, A + PAGE, true));
        assert!(!host_refuses(&m, A + 2 * PAGE, true));
        // Until the last guest page in it is gone.
        m.unmap(A, PAGE).unwrap();
        assert!(host_refuses(&m, A + PAGE, false));
        m.unmap(A + PAGE, PAGE).unwrap();
        assert!(host_refuses(&m, A, false));
        // And what was written there by the way is not found by the next mapping.
        m.map(A, PAGE, RW).unwrap();
        m.write_u64(A, 99).unwrap();
        m.unmap(A, PAGE).unwrap();
        m.map(A, hp, RW).unwrap();
        assert_eq!(m.read_u64(A), Ok(0));
    }
    #[test]
    fn a_store_seen_by_another_thread_is_whole() {
        // One thread stores two values in turn, of eight, four and two bytes; the
        // other reads and must see one of the two and never some bytes of each
        // (R064).
        let mut first = mem();
        first.map(A, PAGE, RW).unwrap();
        let mut second = first.view();
        let (x, y) = (0x7e9c_0067_0011_2233u64, 0u64);
        first.write_u64(A, x).unwrap();
        first.write_u32(A + 8, x as u32).unwrap();
        first.write_u16(A + 16, x as u16).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for i in 0..400_000u64 {
                    let v = if i % 2 == 0 { y } else { x };
                    second.write_u64(A, v).unwrap();
                    second.write_u32(A + 8, v as u32).unwrap();
                    second.write_u16(A + 16, v as u16).unwrap();
                }
                done.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let (a, b, c) = (first.read_u64(A).unwrap(), first.read_u32(A + 8).unwrap(), first.read_u16(A + 16).unwrap());
                assert!(a == x || a == y, "eight bytes read as {a:#x}");
                assert!(b == x as u32 || b == y as u32, "four bytes read as {b:#x}");
                assert!(c == x as u16 || c == y as u16, "two bytes read as {c:#x}");
            }
        });
    }

    #[test]
    fn two_handles_on_one_memory_see_each_others_changes() {
        let mut first = mem();
        first.map(A, PAGE, RW).unwrap();
        first.write_u64(A, 7).unwrap();
        assert!(!first.is_shared());
        let mut second = first.view();
        assert!(first.is_shared() && second.is_shared());
        // What was there is there for both: the memory is one.
        assert_eq!(second.read_u64(A), Ok(7));
        second.write_u64(A, 8).unwrap();
        assert_eq!(first.read_u64(A), Ok(8));
        // A mapping made through one is the other's when it next looks; until it
        // looks, its own list is the old one.
        second.map(A + 4 * PAGE, PAGE, RW).unwrap();
        assert!(first.write_u64(A + 4 * PAGE, 1).is_err());
        first.sync();
        first.write_u64(A + 4 * PAGE, 1).unwrap();
        assert_eq!(second.read_u64(A + 4 * PAGE), Ok(1));
        // A change made on an old list is made on the newest: nothing of the
        // other's is lost.
        second.map(A + 8 * PAGE, PAGE, RW).unwrap();
        first.unmap(A, PAGE).unwrap();
        second.sync();
        assert!(second.read_u64(A).is_err());
        second.write_u64(A + 8 * PAGE, 2).unwrap();
        assert_eq!(first.read_u64(A + 8 * PAGE), Ok(2));
        // Stores into guarded code are counted for all of them.
        assert_eq!((first.guarded_writes(), second.wrote_guarded(), first.guarded_writes()), (0, 1, 1));
    }

    #[test]
    fn a_write_made_only_if_nothing_came_between() {
        let mut m = mem();
        m.map(A, PAGE, RW).unwrap();
        m.write_u64(A, 0x1111_2222_3333_4444).unwrap();
        // The low 32 bits are still what was read: written. Then they are not.
        assert_eq!(m.swap_if(A, 32, 0x3333_4444, 0xaaaa_bbbb), Ok(true));
        assert_eq!(m.swap_if(A, 32, 0x3333_4444, 0xcccc_dddd), Ok(false));
        assert_eq!(m.read_u64(A), Ok(0x1111_2222_aaaa_bbbb));
        for (bits, old, new, after) in [(8u32, 0xbbu64, 0x01u64, 0x1111_2222_aaaa_bb01u64), (16, 0xbb01, 0x0203, 0x1111_2222_aaaa_0203), (64, 0x1111_2222_aaaa_0203, 9, 9)] {
            assert_eq!(m.swap_if(A, bits, old, new), Ok(true));
            assert_eq!(m.read_u64(A), Ok(after));
        }
        // Where it may not be written, a fault, and nothing written.
        m.protect(A, PAGE, R).unwrap();
        assert_eq!(m.swap_if(A, 64, 9, 1), Err(fault(A, Access::Write)));
        assert_eq!(m.read_u64(A), Ok(9));
    }

    #[test]
    fn a_write_made_only_if_nothing_came_between_at_any_address() {
        // R265. Every width at every address of 48 bytes (within a block of
        // sixteen, across two, and across two pages): written if what is there is
        // what was read and not otherwise, and the bytes beside are left.
        let mut m = mem();
        m.map(A, 2 * PAGE, RW).unwrap();
        let fill: Vec<u8> = (0..64u8).map(|i| 0x40 ^ i.wrapping_mul(37)).collect();
        for start in [A + 16, A + PAGE - 24] {
            for bits in [16u32, 32, 64] {
                let bytes = bits as usize / 8;
                for off in 0..40u64 {
                    m.write_bytes(start - 8, &fill).unwrap();
                    let at = start + off;
                    let i = (at - (start - 8)) as usize;
                    let mut old = [0u8; 8];
                    old[..bytes].copy_from_slice(&fill[i..i + bytes]);
                    let (old, new) = (u64::from_le_bytes(old), 0x0123_4567_89ab_cdef ^ off);
                    // Not what is there (one bit of its last byte differs): nothing.
                    assert_eq!(m.swap_if(at, bits, old ^ 1 << (bits - 1), new), Ok(false), "{bits} at {off}");
                    let mut after = vec![0u8; 64];
                    m.read_bytes(start - 8, &mut after).unwrap();
                    assert_eq!(after, fill, "{bits} at {off}");
                    // What is there: written, and that alone.
                    assert_eq!(m.swap_if(at, bits, old, new), Ok(true), "{bits} at {off}");
                    m.read_bytes(start - 8, &mut after).unwrap();
                    let mut want = fill.clone();
                    want[i..i + bytes].copy_from_slice(&new.to_le_bytes()[..bytes]);
                    assert_eq!(after, want, "{bits} at {off}");
                }
            }
        }
        // Across into a page that may not be written: a fault, nothing written.
        m.write_u64(A + PAGE - 8, 7).unwrap();
        m.protect(A + PAGE, PAGE, R).unwrap();
        assert!(m.swap_if(A + PAGE - 3, 64, 0, 1).is_err());
        assert_eq!(m.read_u64(A + PAGE - 8), Ok(7));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_shared_mapping_is_the_files_pages_and_a_childs_too() {
        let mut m = Mem::reserve().unwrap();
        // (Only where the host's page is the guest's.)
        if m.host_page() != PAGE {
            assert!(matches!(m.map_shared(A, PAGE, RW, None), Err(MapError::Range)));
            return;
        }
        let fd = unsafe { libc::memfd_create(c"r64m".as_ptr(), 0) };
        assert!(fd >= 0 && unsafe { libc::ftruncate(fd, 2 * PAGE as i64) } == 0);
        let in_file = |at: i64| {
            let mut v = [0u8; 8];
            assert_eq!(unsafe { libc::pread(fd, v.as_mut_ptr() as *mut libc::c_void, 8, at) }, 8);
            u64::from_le_bytes(v)
        };
        // What is written is in the file, and in another mapping of it.
        m.map_shared(A, 2 * PAGE, RW, Some((fd, 0))).unwrap();
        m.write_u64(A + PAGE + 8, 7).unwrap();
        assert_eq!(in_file(PAGE as i64 + 8), 7);
        m.map_shared(A + 8 * PAGE, PAGE, R, Some((fd, PAGE))).unwrap();
        assert_eq!(m.read_u64(A + 8 * PAGE + 8), Ok(7));
        assert!(m.write_u64(A + 8 * PAGE, 1).is_err());
        // Protected and unmapped as any region; the file keeps what it was given.
        m.protect(A, PAGE, R).unwrap();
        assert!(m.write_u64(A, 1).is_err());
        m.unmap(A, 2 * PAGE).unwrap();
        assert!(m.read_u64(A + PAGE + 8).is_err());
        assert_eq!(in_file(PAGE as i64 + 8), 7);
        // With no file: what a child writes, its parent reads.
        m.map_shared(A + 16 * PAGE, PAGE, RW, None).unwrap();
        m.map(A + 17 * PAGE, PAGE, RW).unwrap();
        let (shared, private) = (m.host(A + 16 * PAGE) as *mut u64, m.host(A + 17 * PAGE) as *mut u64);
        match unsafe { libc::fork() } {
            0 => unsafe {
                shared.write(9);
                private.write(9);
                libc::_exit(0)
            },
            child => {
                assert!(child > 0);
                let mut status = 0;
                assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
            }
        }
        assert_eq!((m.read_u64(A + 16 * PAGE), m.read_u64(A + 17 * PAGE)), (Ok(9), Ok(0)));
        // Mapped over afresh, it is the guest's own again and reads as nothing.
        m.map(A + 16 * PAGE, PAGE, RW).unwrap();
        assert_eq!(m.read_u64(A + 16 * PAGE), Ok(0));
        // A private mapping of the file (R053): the file's bytes are read, what is
        // written stays this mapping's, and the file's own later change is seen in
        // a page not yet written (as Linux has it) and not in one that was.
        m.map_file(A + 24 * PAGE, 2 * PAGE, RW, fd, 0).unwrap();
        assert_eq!(m.read_u64(A + 25 * PAGE + 8), Ok(7));
        m.write_u64(A + 25 * PAGE + 8, 11).unwrap();
        assert_eq!(in_file(PAGE as i64 + 8), 7);
        let five = 5u64.to_le_bytes();
        assert_eq!(unsafe { libc::pwrite(fd, five.as_ptr() as *const libc::c_void, 8, 16) }, 8);
        assert_eq!(unsafe { libc::pwrite(fd, five.as_ptr() as *const libc::c_void, 8, PAGE as i64 + 16) }, 8);
        assert_eq!((m.read_u64(A + 24 * PAGE + 16), m.read_u64(A + 25 * PAGE + 16)), (Ok(5), Ok(0)));
        // Read only, it is not written; protected otherwise and unmapped as any.
        m.map_file(A + 32 * PAGE, PAGE, R, fd, PAGE).unwrap();
        assert!(m.write_u64(A + 32 * PAGE, 1).is_err());
        m.protect(A + 32 * PAGE, PAGE, RW).unwrap();
        m.write_u64(A + 32 * PAGE, 1).unwrap();
        assert_eq!(in_file(PAGE as i64), 0);
        m.unmap(A + 24 * PAGE, 2 * PAGE).unwrap();
        assert!(m.read_u64(A + 24 * PAGE).is_err());
        // A descriptor that is no file is refused, and nothing is left there.
        assert!(matches!(m.map_file(A + 40 * PAGE, PAGE, R, -1, 0), Err(MapError::Host(_))));
        assert!(m.read_u64(A + 40 * PAGE).is_err());
        unsafe { libc::close(fd) };
    }
}
