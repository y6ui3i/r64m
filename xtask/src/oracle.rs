//! The oracle: what the real CPU does, one instruction at a time (ADR 0006, ADR 0012).
//!
//! `xtask step [-x] PROGRAM`, on an x86-64 Linux host, runs a static x86-64 program
//! under ptrace on the host's own CPU and prints the registers and the flags after
//! each instruction, one line each, in the form of `r64m --trace`. The program gets
//! no arguments and no environment, its standard output goes nowhere, and address
//! randomizing is off for it.
//!
//! `cargo xtask oracle HOST [--write DIR] [NAME ...]`, on the machine r64m is written
//! on, builds this for x86-64 Linux, assembles g64m's cases, takes each one's trace on
//! HOST (an ssh name) twice, and compares it with the trace kept in g64m; with
//! `--write` the traces taken are left in DIR as `NAME.trace.gz`.
//!
//! Three things are different in a program that is being stepped, and are put back
//! so that the trace is that of the program run freely:
//! - PUSHF pushes the flags with TF set: the bit is cleared in the word on the stack;
//! - SYSCALL leaves the flags in R11 with TF set: the bit is cleared in R11;
//! - the kernel hides TF in the flags it reports, but not for the instruction after a
//!   POPF (it takes the program to have set the bit itself): TF is never printed. So
//!   a case cannot set TF, which would end it with a signal anyway.
//!
//! A REP string instruction is one line for each repetition, as the CPU stops after
//! each.
//!
//! With `-x` a line also has MXCSR, without its six status bits (with `-y`, with
//! them: R116), and each XMM register that is not what it was on the line before, as
//! `X3=high:low`. They start as the kernel starts them: MXCSR 1F80h and every
//! register zero. With `-y` it has those and, after them, the upper 128 bits of each
//! YMM register that are not what they were, as `Y3=high:low` (R110).
//!
//! This is g64m's `tools/oracle/step64.c` written again (ADR 0012), and prints what
//! that prints, byte for byte (R102). No crate from outside: the C library's calls
//! are declared here.

use super::{cargo, fail, must, root};
use std::path::{Path, PathBuf};
use std::process::Command;

/// g64m's checkout: beside this one, or where `R64M_G64M` says.
fn g64m() -> PathBuf {
    match std::env::var_os("R64M_G64M") {
        Some(dir) => PathBuf::from(dir),
        None => root().join("../g64m"),
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod step {
    use std::ffi::{CString, c_char, c_int, c_long, c_void};
    use std::io::Write;

    unsafe extern "C" {
        fn fork() -> c_int;
        fn personality(persona: std::ffi::c_ulong) -> c_int;
        fn open(path: *const c_char, flags: c_int, ...) -> c_int;
        fn dup2(from: c_int, to: c_int) -> c_int;
        fn execve(path: *const c_char, args: *const *const c_char, env: *const *const c_char) -> c_int;
        fn _exit(code: c_int) -> !;
        fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
        fn kill(pid: c_int, signal: c_int) -> c_int;
        fn ptrace(request: c_int, ...) -> c_long;
    }

    const ADDR_NO_RANDOMIZE: std::ffi::c_ulong = 0x004_0000;
    const O_WRONLY: c_int = 1;
    const SIGKILL: c_int = 9;
    const SIGTRAP: c_int = 5;
    const TRACEME: c_int = 0;
    const PEEKTEXT: c_int = 1;
    const PEEKDATA: c_int = 2;
    const POKEDATA: c_int = 5;
    const SINGLESTEP: c_int = 9;
    const GETREGS: c_int = 12;
    const SETREGS: c_int = 13;
    const GETFPREGS: c_int = 14;
    const GETREGSET: c_int = 0x4204;
    /// The kind of register set that is the XSAVE area.
    const XSTATE: c_long = 0x202;
    /// Where in that area the upper halves of the sixteen YMM registers are (an Ivy
    /// Bridge's layout: the 512 bytes of FXSAVE, a header of 64, then these).
    const YMM_AT: usize = 576;
    const SETOPTIONS: c_int = 0x4200;
    const O_EXITKILL: c_long = 0x10_0000;
    /// The trap flag, in RFLAGS.
    const TF: u64 = 0x100;

    // The kernel's `user_regs_struct`: 27 words, these among them.
    const R15: usize = 0;
    const R14: usize = 1;
    const R13: usize = 2;
    const R12: usize = 3;
    const RBP: usize = 4;
    const RBX: usize = 5;
    const R11: usize = 6;
    const R10: usize = 7;
    const R9: usize = 8;
    const R8: usize = 9;
    const RAX: usize = 10;
    const RCX: usize = 11;
    const RDX: usize = 12;
    const RSI: usize = 13;
    const RDI: usize = 14;
    const RIP: usize = 16;
    const EFLAGS: usize = 18;
    const RSP: usize = 19;

    /// The kernel's `user_fpregs_struct`: the 512 bytes of FXSAVE. MXCSR is at byte
    /// 24 and the sixteen XMM registers from byte 160.
    #[repr(C, align(16))]
    struct Floats([u8; 512]);

    impl Floats {
        fn mxcsr(&self) -> u32 {
            u32::from_le_bytes(self.0[24..28].try_into().unwrap())
        }

        fn xmm(&self, i: usize) -> &[u8] {
            &self.0[160 + 16 * i..176 + 16 * i]
        }
    }

    /// The XSAVE area, as the kernel gives it.
    #[repr(C, align(64))]
    struct Area([u8; 4096]);

    #[repr(C)]
    struct Piece {
        base: *mut u8,
        len: usize,
    }

    pub fn run(program: &str, floats: bool, upper: bool) -> i32 {
        let path = CString::new(program).unwrap();
        let mut status: c_int = 0;
        let mut r = [0u64; 27];
        let mut f = Floats([0; 512]);
        // What was printed of MXCSR and of each XMM register last.
        let mut seen = Floats([0; 512]);
        let mut area = Area([0; 4096]);
        let mut seen_upper = [0u8; 256];
        seen.0[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
        let nothing = std::ptr::null_mut::<c_void>();
        unsafe {
            let pid = fork();
            if pid == 0 {
                personality(ADDR_NO_RANDOMIZE);
                let fd = open(c"/dev/null".as_ptr(), O_WRONLY);
                dup2(fd, 1);
                ptrace(TRACEME, 0, nothing, nothing);
                let args = [path.as_ptr(), std::ptr::null()];
                let env = [std::ptr::null::<c_char>()];
                execve(path.as_ptr(), args.as_ptr(), env.as_ptr());
                _exit(127);
            }
            waitpid(pid, &mut status, 0);
            if status & 0xff != 0x7f {
                eprintln!("xtask step: the program did not start");
                return 2;
            }
            ptrace(SETOPTIONS, pid, nothing, O_EXITKILL);
            ptrace(GETREGS, pid, nothing, r.as_mut_ptr());
            let mut out = std::io::BufWriter::with_capacity(1 << 16, std::io::stdout().lock());
            let mut pending: c_int = 0;
            loop {
                // The first bytes of the instruction about to run, to know a PUSHF
                // or a SYSCALL.
                let code = ptrace(PEEKTEXT, pid, r[RIP], nothing) as u64;
                let (mut b0, mut b1) = (code as u8, (code >> 8) as u8);
                if b0 == 0x66 || b0 & 0xf0 == 0x40 {
                    b0 = b1;
                    b1 = (code >> 16) as u8;
                }
                // A signal that stopped the program before this step is handed to
                // it now: its handler is entered, or it ends (R119).
                ptrace(SINGLESTEP, pid, nothing, pending as usize as *mut c_void);
                pending = 0;
                waitpid(pid, &mut status, 0);
                // Ended, by itself or by a signal.
                if status & 0x7f == 0 || ((status & 0x7f) + 1) as i8 >> 1 > 0 {
                    break;
                }
                // A signal of the program's own, not the step's: the instruction did
                // not end, and there is no line for it. The next step delivers it,
                // and its line is the handler's first instruction about to run.
                let signal = status >> 8 & 0xff;
                if signal != SIGTRAP {
                    pending = signal;
                    continue;
                }
                ptrace(GETREGS, pid, nothing, r.as_mut_ptr());
                if b0 == 0x9c {
                    let word = ptrace(PEEKDATA, pid, r[RSP], nothing) as u64;
                    ptrace(POKEDATA, pid, r[RSP], word & !TF);
                } else if b0 == 0x0f && b1 == 0x05 {
                    r[R11] &= !TF;
                    ptrace(SETREGS, pid, nothing, r.as_ptr());
                }
                let _ = write!(
                    out,
                    "RIP={:016X} RAX={:016X} RCX={:016X} RDX={:016X} RBX={:016X} RSP={:016X} RBP={:016X} \
                     RSI={:016X} RDI={:016X} R8={:016X} R9={:016X} R10={:016X} R11={:016X} R12={:016X} \
                     R13={:016X} R14={:016X} R15={:016X} F={:08X}",
                    r[RIP], r[RAX], r[RCX], r[RDX], r[RBX], r[RSP], r[RBP], r[RSI], r[RDI], r[R8], r[R9], r[R10], r[R11],
                    r[R12], r[R13], r[R14], r[R15], r[EFLAGS] & !TF
                );
                if floats {
                    ptrace(GETFPREGS, pid, nothing, f.0.as_mut_ptr());
                    // Without its six flags; with `-y`, whole (R116).
                    let shown = if upper { 0xffff } else { 0xffc0 };
                    if f.mxcsr() & shown != seen.mxcsr() & shown {
                        let _ = write!(out, " MXCSR={:04X}", f.mxcsr() & shown);
                    }
                    seen.0[24..28].copy_from_slice(&f.0[24..28]);
                    for i in 0..16 {
                        if f.xmm(i) != seen.xmm(i) {
                            let x = f.xmm(i);
                            let word = |k: usize| u32::from_le_bytes(x[4 * k..4 * k + 4].try_into().unwrap());
                            let _ = write!(out, " X{i}={:08X}{:08X}:{:08X}{:08X}", word(3), word(2), word(1), word(0));
                            seen.0[160 + 16 * i..176 + 16 * i].copy_from_slice(x);
                        }
                    }
                }
                if upper {
                    let mut piece = Piece { base: area.0.as_mut_ptr(), len: area.0.len() };
                    if ptrace(GETREGSET, pid, XSTATE, &mut piece as *mut Piece) != 0 || piece.len < YMM_AT + 256 {
                        let _ = out.flush();
                        eprintln!("xtask step: this machine gives no YMM registers");
                        kill(pid, SIGKILL);
                        return 2;
                    }
                    for i in 0..16 {
                        let y = &area.0[YMM_AT + 16 * i..YMM_AT + 16 * i + 16];
                        if y != &seen_upper[16 * i..16 * i + 16] {
                            let word = |k: usize| u64::from_le_bytes(y[8 * k..8 * k + 8].try_into().unwrap());
                            let _ = write!(out, " Y{i}={:016X}:{:016X}", word(1), word(0));
                            seen_upper[16 * i..16 * i + 16].copy_from_slice(y);
                        }
                    }
                }
                let _ = out.write_all(b"\n");
            }
            let _ = out.flush();
        }
        0
    }
}

/// `xtask cpuid`: what this machine's CPUID says, every leaf and subleaf, a line
/// each: the leaf, the subleaf, and EAX, EBX, ECX, EDX (R120). Run on the machine
/// r64m is held to, and on any other that traces are taken on, to know which CPU
/// it is.
pub fn cpuid() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::__cpuid_count;
        let line = |leaf: u32, sub: u32| {
            let r = __cpuid_count(leaf, sub);
            println!("{leaf:08x} {sub:02x} {:08x} {:08x} {:08x} {:08x}", r.eax, r.ebx, r.ecx, r.edx);
            r
        };
        for base in [0u32, 0x8000_0000] {
            let top = __cpuid_count(base, 0).eax;
            for leaf in base..=top.min(base + 0x40) {
                // The leaves with subleaves: caches until a kind of 0; leaf 7's as
                // many as its first says; the levels of leaf 0Bh until one is
                // empty; a subleaf of leaf 0Dh for each part of the state.
                let subs = match leaf {
                    4 => (0..16).take_while(|&s| __cpuid_count(4, s).eax & 31 != 0).count() as u32 + 1,
                    7 => __cpuid_count(7, 0).eax + 1,
                    0xb => (0..8).take_while(|&s| __cpuid_count(0xb, s).ecx >> 8 & 255 != 0).count() as u32 + 1,
                    0xd => 8,
                    _ => 1,
                };
                for sub in 0..subs {
                    line(leaf, sub);
                }
            }
        }
        true
    }
    #[cfg(not(target_arch = "x86_64"))]
    fail("cpuid: this is not an x86-64 machine")
}

/// `xtask step [-x | -y] PROGRAM`: the program's trace on this machine's own CPU.
pub fn step(args: &[String]) -> ! {
    let upper = args.first().is_some_and(|a| a == "-y");
    let floats = upper || args.first().is_some_and(|a| a == "-x");
    let [program] = &args[floats as usize..] else { fail("step [-x | -y] PROGRAM") };
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    std::process::exit(step::run(program, floats, upper));
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    fail(format_args!("step {program}: the oracle is the CPU itself, and this is not an x86-64 Linux host"))
}

/// The target the oracle is built for.
const ORACLE: &str = "x86_64-unknown-linux-musl";
/// Where on the host it and the cases are put.
const THERE: &str = "r64m-oracle";

fn output(c: &mut Command) -> Vec<u8> {
    let out = c.output().unwrap_or_else(|e| fail(format_args!("{c:?}: {e}")));
    if !out.status.success() {
        fail(format_args!("{c:?}: {}\n{}", out.status, String::from_utf8_lossy(&out.stderr).trim_end()));
    }
    out.stdout
}

/// `cargo xtask oracle HOST [--write DIR] [NAME ...]`: the traces of g64m's cases taken
/// on HOST by `xtask step`, each twice, and compared with the ones kept in g64m.
pub fn oracle(mut args: Vec<String>) -> bool {
    let write = super::option(&mut args, "--write");
    if args.is_empty() {
        fail("oracle HOST [--write DIR] [NAME ...]");
    }
    let host = args.remove(0);
    let g64m = g64m();
    let staged = root().join("target/oracle");
    std::fs::create_dir_all(staged.join("t")).unwrap_or_else(|e| fail(format_args!("{}: {e}", staged.display())));

    // The cases: those in assembly are built here, those in C are kept built.
    let mut names = Vec::new();
    for (dir, ext) in [("tests/asm64", "asm"), ("tests/c64", "elf")] {
        let entries = std::fs::read_dir(g64m.join(dir)).unwrap_or_else(|e| fail(format_args!("g64m's {dir}: {e}")));
        for path in entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == ext)) {
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            if !args.is_empty() && !args.contains(&name) {
                continue;
            }
            let built = staged.join("t").join(&name);
            if ext == "asm" {
                must(Command::new("nasm").arg("-w-other").arg("-I").arg(g64m.join("tests/asm64/")).args(["-f", "bin", "-o"]).arg(&built).arg(&path));
            } else {
                std::fs::copy(&path, &built).unwrap_or_else(|e| fail(format_args!("{}: {e}", path.display())));
            }
            names.push(name);
        }
    }
    names.sort();
    if names.is_empty() {
        fail("no case of that name");
    }

    must(cargo().args(["build", "--release", "--manifest-path", "xtask/Cargo.toml", "--target", ORACLE]));
    let step = root().join("xtask/target").join(ORACLE).join("release/xtask");
    must(Command::new("ssh").arg(&host).arg(format!("rm -rf {THERE} && mkdir -p {THERE}/t")));
    must(Command::new("scp").arg("-q").arg(&step).arg(format!("{host}:{THERE}/")));
    let mut copy = Command::new("scp");
    copy.arg("-q");
    for name in &names {
        copy.arg(staged.join("t").join(name));
    }
    must(copy.arg(format!("{host}:{THERE}/t/")));

    let mut ok = true;
    for name in &names {
        // The cases named x_ and cx_ use SSE: their traces have the XMM registers too.
        let x = if name.starts_with("x_") || name.starts_with("cx_") { "-x " } else { "" };
        // Twice: a trace that is not the same on two runs is no trace to compare with.
        let taken = Command::new("ssh")
            .arg(&host)
            .arg(format!(
                "cd {THERE} && chmod +x t/{name} && ./xtask step {x}t/{name} > t/{name}.1 && ./xtask step {x}t/{name} > t/{name}.2 && cmp -s t/{name}.1 t/{name}.2 && cat t/{name}.1"
            ))
            .output()
            .unwrap_or_else(|e| fail(format_args!("ssh: {e}")));
        if !taken.status.success() {
            ok = false;
            println!("FAIL  {name}: the oracle's two runs differ, or it did not run: {}", String::from_utf8_lossy(&taken.stderr).trim_end());
            continue;
        }
        let lines = taken.stdout.iter().filter(|&&b| b == b'\n').count();
        let kept = g64m.join("tests/expected64").join(format!("{name}.trace.gz"));
        let said = if !kept.exists() {
            "no trace kept to compare with".to_string()
        } else if output(Command::new("gzip").arg("-dc").arg(&kept)) == taken.stdout {
            "as the trace kept".to_string()
        } else {
            ok = false;
            "DIFFERS from the trace kept".to_string()
        };
        println!("{}  {name}: {lines} lines, {said}", if said.starts_with("DIFFERS") { "FAIL" } else { "ok  " });
        if let Some(dir) = &write {
            let to = Path::new(dir).join(format!("{name}.trace.gz"));
            std::fs::create_dir_all(dir).unwrap_or_else(|e| fail(format_args!("{dir}: {e}")));
            let mut gzip = Command::new("gzip").args(["-9nc"]).stdin(std::process::Stdio::piped()).stdout(std::fs::File::create(&to).unwrap_or_else(|e| fail(format_args!("{}: {e}", to.display())))).spawn().unwrap_or_else(|e| fail(format_args!("gzip: {e}")));
            std::io::Write::write_all(gzip.stdin.as_mut().unwrap(), &taken.stdout).unwrap_or_else(|e| fail(format_args!("gzip: {e}")));
            drop(gzip.stdin.take());
            if !gzip.wait().is_ok_and(|s| s.success()) {
                fail(format_args!("gzip: {}", to.display()));
            }
        }
    }
    ok
}

#[path = "../../tests/vectors/gen.rs"]
#[allow(dead_code)]
mod generator;

/// `cargo xtask vectors HOST [NAME ...]`: a case for each row of r64m's instruction
/// table (`tests/vectors/gen.rs` makes them from what `r64m --rows` lists), its trace
/// taken on HOST by `xtask step -y`, twice, and kept as
/// `tests/vectors/NAME.trace.gz`. The test `vectors` holds r64m to them.
pub fn vectors(mut args: Vec<String>) -> bool {
    if args.is_empty() {
        fail("vectors HOST [--cpu=haswell] [NAME ...]");
    }
    // `--cpu=haswell`: the rows r64m has as that CPU and not without, and the cases
    // of that CPU that are not made from rows (R233). HOST is then to be a machine
    // that has them.
    let cpu = args.iter().position(|a| a.starts_with("--cpu=")).map(|at| args.remove(at)["--cpu=".len()..].to_string());
    if args.is_empty() {
        fail("vectors HOST [--cpu=haswell] [NAME ...]");
    }
    let host = args.remove(0);
    let listed = output(cargo().args(["run", "--release", "--quiet", "--", "--rows"]));
    let rows = generator::rows(&String::from_utf8_lossy(&listed));
    let mut others = generator::others(&rows);
    let mut rows: Vec<(String, generator::Row)> = rows.into_iter().map(|row| (row.case(), row)).collect();
    if let Some(cpu) = &cpu {
        let plain: Vec<generator::Row> = rows.into_iter().map(|(_, row)| row).collect();
        let listed = output(cargo().args(["run", "--release", "--quiet", "--", &format!("--cpu={cpu}"), "--rows"]));
        let all = generator::rows(&String::from_utf8_lossy(&listed));
        others = generator::others_of_haswell(&all);
        rows = generator::later(&plain, all, cpu);
    }
    let staged = root().join("target/vectors");
    let _ = std::fs::remove_dir_all(&staged);
    std::fs::create_dir_all(staged.join("t")).unwrap_or_else(|e| fail(format_args!("{}: {e}", staged.display())));
    let mut names = Vec::new();
    for (name, row) in &rows {
        let name = name.clone();
        if !args.is_empty() && !args.contains(&name) {
            continue;
        }
        let Some(program) = generator::program(row) else { continue };
        std::fs::write(staged.join("t").join(&name), program).unwrap_or_else(|e| fail(format_args!("{name}: {e}")));
        names.push(name);
    }
    for other in others {
        if !args.is_empty() && !args.iter().any(|a| a == other.name) {
            continue;
        }
        std::fs::write(staged.join("t").join(other.name), other.program).unwrap_or_else(|e| fail(format_args!("{}: {e}", other.name)));
        names.push(other.name.to_string());
    }
    if names.is_empty() {
        fail("no row of that name");
    }
    std::fs::write(staged.join("names"), names.join("\n") + "\n").unwrap_or_else(|e| fail(format_args!("names: {e}")));

    must(cargo().args(["build", "--release", "--manifest-path", "xtask/Cargo.toml", "--target", ORACLE]));
    let step = root().join("xtask/target").join(ORACLE).join("release/xtask");
    must(Command::new("ssh").arg(&host).arg(format!("rm -rf {THERE} && mkdir -p {THERE}/out")));
    must(Command::new("scp").arg("-q").arg("-r").arg(&step).arg(staged.join("t")).arg(staged.join("names")).arg(format!("{host}:{THERE}/")));
    // Each twice: a trace that is not the same on two runs is no trace to keep.
    let taken = Command::new("ssh")
        .arg(&host)
        .arg(format!(
            "cd {THERE} && chmod +x t/* && while read n; do ./xtask step -y t/$n > $n.1 2> $n.err && ./xtask step -y t/$n > $n.2 2>> $n.err && cmp -s $n.1 $n.2 && test ! -s $n.err && gzip -9nc $n.1 > out/$n.trace.gz || echo \"FAIL  $n: $(cat $n.err)\"; rm -f $n.1 $n.2; done < names"
        ))
        .output()
        .unwrap_or_else(|e| fail(format_args!("ssh: {e}")));
    let said = String::from_utf8_lossy(&taken.stdout);
    print!("{said}");
    let to = root().join("tests/vectors");
    must(Command::new("scp").arg("-q").arg("-r").arg(format!("{host}:{THERE}/out/.")).arg(&to));
    let kept = names.iter().filter(|n| !said.contains(&format!("FAIL  {n}:"))).count();
    println!("{kept} of {} traces taken on {host} and kept in tests/vectors", names.len());
    taken.status.success() && kept == names.len()
}

// ---- RCPSS and RSQRTSS: the CPU's own approximations (R103) ---------------------------

#[cfg(target_arch = "x86_64")]
mod approx_cpu {
    use std::arch::x86_64::*;

    pub fn rcp(x: u32) -> u32 {
        unsafe { _mm_cvtsi128_si32(_mm_castps_si128(_mm_rcp_ss(_mm_castsi128_ps(_mm_cvtsi32_si128(x as i32))))) as u32 }
    }

    pub fn rsqrt(x: u32) -> u32 {
        unsafe { _mm_cvtsi128_si32(_mm_castps_si128(_mm_rsqrt_ss(_mm_castsi128_ps(_mm_cvtsi32_si128(x as i32))))) as u32 }
    }
}

#[path = "../../src/cpu/approx.rs"]
#[allow(dead_code)]
mod approx;

/// `xtask approx tables`, on an x86-64 host: the two tables its CPU answers RCPSS and
/// RSQRTSS from, as the Rust that `src/cpu/approx.rs` keeps them in. `xtask approx
/// check`: that file's two functions against the CPU's instructions for every one of
/// the 2^32 operands.
pub fn approx(args: &[String]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        use approx_cpu::{rcp, rsqrt};
        match args.first().map(String::as_str) {
            Some("tables") => {
                // The 12 bits under a result's exponent, for each of the 2048 operands
                // that differ in what the result depends on: for RCPSS the fraction's
                // top 11 bits; for RSQRTSS the exponent's lowest bit and the
                // fraction's top 10.
                let table = |name: &str, of: &dyn Fn(u32) -> u32| {
                    println!("pub const {name}: [u16; 2048] = [");
                    for row in 0..128u32 {
                        let line: Vec<String> = (0..16).map(|i| format!("0x{:03x}", of(row * 16 + i) >> 11 & 0xfff)).collect();
                        println!("    {},", line.join(", "));
                    }
                    println!("];");
                };
                table("RCP", &|i| rcp(127 << 23 | i << 12));
                println!();
                // Index: the exponent's lowest bit first (0 for an even exponent, as
                // 2.0 has), then the fraction's top ten bits.
                table("RSQRT", &|i| rsqrt((128 - (i >> 10)) << 23 | (i & 0x3ff) << 13));
                true
            }
            Some("check") => {
                let mut wrong = [0u64; 2];
                let mut first = [None, None];
                for x in 0..=u32::MAX {
                    for (k, (cpu, model)) in [(rcp(x), approx::rcp(x)), (rsqrt(x), approx::rsqrt(x))].into_iter().enumerate() {
                        if cpu != model {
                            wrong[k] += 1;
                            first[k].get_or_insert((x, cpu, model));
                        }
                    }
                }
                for (k, name) in ["rcp", "rsqrt"].into_iter().enumerate() {
                    match first[k] {
                        None => println!("{name}: the CPU's for every one of the 4,294,967,296 operands"),
                        Some((x, cpu, model)) => println!("{name}: {} operands differ; the first: {x:08x}, the CPU's {cpu:08x}, the model's {model:08x}", wrong[k]),
                    }
                }
                wrong == [0, 0]
            }
            _ => fail("approx tables | approx check"),
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    fail(format_args!("approx {args:?}: the tables are the CPU's own, and this is not an x86-64 host"))
}

// ---- The four string comparisons of SSE4.2 (R107) -------------------------------------

#[path = "../../src/cpu/strings.rs"]
#[allow(dead_code)]
mod strings;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod strings_cpu {
    use std::arch::asm;
    use std::arch::x86_64::*;
    use std::ffi::{c_int, c_long, c_void};

    unsafe extern "C" {
        fn mmap(at: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: c_long) -> *mut c_void;
    }

    /// A page that can be written and run, for the instruction to be tried.
    pub fn page() -> *mut u8 {
        // PROT_READ | PROT_WRITE | PROT_EXEC; MAP_PRIVATE | MAP_ANONYMOUS.
        let p = unsafe { mmap(std::ptr::null_mut(), 4096, 7, 0x22, -1, 0) };
        assert!(p as isize != -1, "no page for the instruction");
        p as *mut u8
    }

    /// What the CPU left: RCX, XMM0, and the flags CF, ZF, SF, OF, PF, AF as bits 0,
    /// 6, 7, 11, 2, 4 of a word, where RFLAGS has them.
    pub struct Left {
        pub rcx: u64,
        pub xmm0: u128,
        pub flags: u64,
    }

    /// Runs `66 [48] 0F 3A op CA byte`: the instruction with XMM1 its first operand
    /// and XMM2 its second, written into `page` and called.
    pub fn run(page: *mut u8, op: u8, wide: bool, byte: u8, first: u128, second: u128, rax: u64, rdx: u64) -> Left {
        let mut code = vec![0x66];
        if wide {
            code.push(0x48);
        }
        // Then LAHF and SETO AL, so that the flags come back in AX; and RET.
        code.extend([0x0f, 0x3a, op, 0xca, byte, 0x9f, 0x0f, 0x90, 0xc0, 0xc3]);
        let (mut rcx, mut flags) = (0x5a5a_5a5a_5a5a_5a5au64, rax);
        let mut xmm0: __m128i;
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), page, code.len());
            let (a, b) = (std::mem::transmute::<u128, __m128i>(first), std::mem::transmute::<u128, __m128i>(second));
            asm!(
                "call {f}",
                f = in(reg) page,
                inout("rax") flags,
                inout("rdx") rdx => _,
                inout("rcx") rcx,
                inout("xmm0") _mm_set1_epi8(0x5a) => xmm0,
                in("xmm1") a,
                in("xmm2") b,
            );
            // AH has SF, ZF, AF, PF, CF where RFLAGS's low byte has them; AL is OF.
            let left = Left { rcx, xmm0: std::mem::transmute::<__m128i, u128>(xmm0), flags: (flags >> 8 & 0xd5) | (flags & 1) << 11 };
            left
        }
    }
}

/// `xtask strings check [MILLIONS]`, on an x86-64 Linux host: `src/cpu/strings.rs`
/// against the CPU's PCMPESTRM, PCMPESTRI, PCMPISTRM and PCMPISTRI, every byte, with
/// and without REX.W, on operands made to collide.
pub fn strings(args: &[String]) -> bool {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        if args.first().map(String::as_str) != Some("check") {
            fail("strings check [MILLIONS]");
        }
        let trials = args.get(1).and_then(|n| n.parse::<u64>().ok()).unwrap_or(20) * 1_000_000;
        let page = strings_cpu::page();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        // A string: bytes of a few values, so that elements are equal and ranges are
        // met; zeros now and then; or any bytes.
        const FEW: [u8; 8] = [0x61, 0x62, 0x63, 0x7f, 0x80, 0xff, 0x01, 0x00];
        let mut wrong = [0u64; 4];
        let mut first_wrong: [Option<String>; 4] = [None, None, None, None];
        let mut upper = [[0u64; 2]; 2];
        for trial in 0..trials {
            let kind = next();
            let string = |next: &mut dyn FnMut() -> u64| -> u128 {
                let mut bytes = [0u8; 16];
                let how = next() % 4;
                for b in bytes.iter_mut() {
                    let r = next();
                    *b = match how {
                        0 => r as u8,
                        // No zero but, at most, one near the end.
                        1 => FEW[(r % 7) as usize],
                        _ => FEW[(r % 8) as usize],
                    };
                }
                if how == 1 && next() % 2 == 0 {
                    bytes[(8 + next() % 8) as usize] = 0;
                }
                u128::from_le_bytes(bytes)
            };
            let (first, second) = (string(&mut next), string(&mut next));
            // A length: about the edges, or anything.
            let length = |next: &mut dyn FnMut() -> u64| -> u64 {
                let r = next();
                match r % 8 {
                    0 => r >> 8,
                    1 => [0x8000_0000u64, 0x7fff_ffff, 0xffff_ffff, 0x8000_0000_0000_0000, 0x1_0000_0000, 0xffff_ffff_0000_0005, 0x1_0000_0010, 0][(r >> 8) as usize % 8],
                    _ => (((r >> 8) % 37) as i64 - 18) as u64,
                }
            };
            let (rax, rdx) = (length(&mut next), length(&mut next));
            let (op, wide, byte) = (0x60 + (kind % 4) as u8, kind >> 2 & 1 != 0, (kind >> 8) as u8);
            let cpu = strings_cpu::run(page, op, wide, byte, first, second, rax, rdx);
            let model = strings::compare(first, second, (op < 0x62).then_some((rax, rdx, wide)), byte);
            let same = cpu.flags == model.flags
                && if op & 1 != 0 { cpu.rcx as u32 == model.index(byte) && cpu.xmm0 == u128::from_le_bytes([0x5a; 16]) } else { cpu.xmm0 == model.mask(byte) && cpu.rcx == 0x5a5a_5a5a_5a5a_5a5a };
            if op & 1 != 0 {
                // What became of RCX's upper half: counted, zero or not.
                upper[wide as usize][(cpu.rcx >> 32 != 0) as usize] += 1;
            }
            if !same {
                let k = (op - 0x60) as usize;
                wrong[k] += 1;
                first_wrong[k].get_or_insert_with(|| {
                    format!(
                        "trial {trial}: byte {byte:02x}, REX.W {wide}, first {first:032x}, second {second:032x}, RAX {rax:x}, RDX {rdx:x}: the CPU's RCX {:x} XMM0 {:032x} flags {:03x}; the function's index {:x} mask {:032x} flags {:03x}",
                        cpu.rcx,
                        cpu.xmm0,
                        cpu.flags,
                        model.index(byte),
                        model.mask(byte),
                        model.flags
                    )
                });
            }
        }
        for (k, name) in ["pcmpestrm", "pcmpestri", "pcmpistrm", "pcmpistri"].into_iter().enumerate() {
            match &first_wrong[k] {
                None => println!("{name}: the CPU's on every operand tried"),
                Some(first) => println!("{name}: {} differ; the first: {first}", wrong[k]),
            }
        }
        println!("{trials} tried in all. RCX's upper half after an index: without REX.W zero {} times, not zero {}; with REX.W zero {}, not zero {}", upper[0][0], upper[0][1], upper[1][0], upper[1][1]);
        wrong == [0; 4]
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    fail(format_args!("strings {args:?}: the comparison is the CPU's own, and this is not an x86-64 Linux host"))
}

// ---- F16C's two conversions (R113; by `soft` since R116) -------------------------------

#[cfg(target_arch = "x86_64")]
mod half_cpu {
    use std::arch::x86_64::*;

    #[target_feature(enable = "f16c")]
    pub unsafe fn to_single(h: u16) -> u32 {
        _mm_cvtsi128_si32(_mm_castps_si128(_mm_cvtph_ps(_mm_cvtsi32_si128(h as i32)))) as u32
    }

    /// By the byte's value: 0 to 3 a rounding of its own, 4 MXCSR's.
    #[target_feature(enable = "f16c")]
    pub unsafe fn to_half(x: u32, byte: u8) -> u16 {
        let single = _mm_castsi128_ps(_mm_cvtsi32_si128(x as i32));
        let half = match byte {
            0 => _mm_cvtps_ph::<0>(single),
            1 => _mm_cvtps_ph::<1>(single),
            2 => _mm_cvtps_ph::<2>(single),
            3 => _mm_cvtps_ph::<3>(single),
            _ => _mm_cvtps_ph::<4>(single),
        };
        _mm_cvtsi128_si32(half) as u16
    }

    /// MXCSR as given, its flags down; and MXCSR as it is.
    #[allow(deprecated)]
    pub unsafe fn set(mxcsr: u32) {
        unsafe { _mm_setcsr(mxcsr) }
    }

    #[allow(deprecated)]
    pub unsafe fn get() -> u32 {
        unsafe { _mm_getcsr() }
    }
}

/// `xtask half check`, on an x86-64 host with F16C: `soft`'s two conversions against
/// the CPU's VCVTPH2PS for every number of 16 bits, and against its VCVTPS2PH for
/// every single by each of the byte's four roundings and by each of MXCSR's four;
/// each under MXCSR's two bits for denormals, off and on; the result and the six
/// flags.
pub fn half(args: &[String]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if args.first().map(String::as_str) != Some("check") {
            fail("half check");
        }
        if !std::arch::is_x86_feature_detected!("f16c") {
            fail("this CPU has no F16C");
        }
        let mut ok = true;
        for denormals in 0..4u32 {
            let bits = (denormals & 1) << 6 | (denormals >> 1) << 15;
            let (mut wrong, mut first) = (0u64, None);
            for h in 0..=u16::MAX {
                let cpu = unsafe {
                    half_cpu::set(0x1f80 | bits);
                    let v = half_cpu::to_single(h);
                    let flags = half_cpu::get() & 63;
                    half_cpu::set(0x1f80);
                    (v, flags)
                };
                let model = soft::half_to_single(h, 0x1f80 | bits);
                if cpu != model {
                    wrong += 1;
                    first.get_or_insert((h, cpu, model));
                }
            }
            match first {
                None => println!("to a single, MXCSR {:04x}: the CPU's for every one of the 65,536", 0x1f80 | bits),
                Some((h, cpu, model)) => println!("to a single, MXCSR {:04x}: {wrong} differ; the first: {h:04x}, the CPU's {:08x} with flags {:02x}, the function's {:08x} with {:02x}", 0x1f80 | bits, cpu.0, cpu.1, model.0, model.1),
            }
            ok &= wrong == 0;
            // The byte's own four roundings, then MXCSR's four by the byte's value 4.
            for way in 0..8u32 {
                let (byte, mode) = if way < 4 { (way as u8, way) } else { (4, way - 4) };
                let mxcsr = 0x1f80 | bits | if way < 4 { 0 } else { mode << 13 };
                let (mut wrong, mut first) = (0u64, None);
                for x in 0..=u32::MAX {
                    let cpu = unsafe {
                        half_cpu::set(mxcsr);
                        let v = half_cpu::to_half(x, byte);
                        let flags = half_cpu::get() & 63;
                        (v, flags)
                    };
                    let model = soft::single_to_half(x, mode, mxcsr);
                    if cpu != model {
                        wrong += 1;
                        first.get_or_insert((x, cpu, model));
                    }
                }
                unsafe { half_cpu::set(0x1f80) };
                let how = ["to the nearest", "down", "up", "toward zero"][mode as usize];
                let by = if way < 4 { "by the byte" } else { "by MXCSR" };
                match first {
                    None => println!("to 16 bits, {how}, {by}, MXCSR {mxcsr:04x}: the CPU's for every one of the 4,294,967,296 singles"),
                    Some((x, cpu, model)) => println!("to 16 bits, {how}, {by}, MXCSR {mxcsr:04x}: {wrong} differ; the first: {x:08x}, the CPU's {:04x} with flags {:02x}, the function's {:04x} with {:02x}", cpu.0, cpu.1, model.0, model.1),
                }
                ok &= wrong == 0;
            }
        }
        ok
    }
    #[cfg(not(target_arch = "x86_64"))]
    fail(format_args!("half {args:?}: the conversions are the CPU's own, and this is not an x86-64 host"))
}

// ---- Arithmetic under MXCSR (R116) ----------------------------------------------------

#[path = "../../src/cpu/soft.rs"]
#[allow(dead_code)]
mod soft;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod float_cpu {
    use std::arch::asm;
    use std::arch::x86_64::*;

    /// Runs `prefix 0F op C1` (XMM0 with XMM1) from `page` with MXCSR as given:
    /// XMM0's low 64 bits after, and MXCSR after.
    pub fn run(page: *mut u8, prefix: u8, op: u8, a: u64, b: u64, mxcsr: u32) -> (u64, u32) {
        let (x, _, _, mxcsr) = any(page, &[prefix, 0x0f, op, 0xc1], a, b, 0, mxcsr);
        (x, mxcsr)
    }

    /// Runs an instruction from `page` with XMM0, XMM1, RAX and MXCSR as given:
    /// XMM0's low 64 bits, RAX, the flags (CF, PF, ZF as RFLAGS has them, by LAHF)
    /// and MXCSR after. The instruction is given whole, and is followed here by
    /// what keeps RAX and takes the flags.
    pub fn any(page: *mut u8, instruction: &[u8], a: u64, b: u64, rax: u64, mxcsr: u32) -> (u64, u64, u64, u32) {
        // mov rcx, rax; lahf; mov edx, eax; mov rax, rcx; ret
        let mut code = instruction.to_vec();
        code.extend([0x48, 0x89, 0xc1, 0x9f, 0x89, 0xc2, 0x48, 0x89, 0xc8, 0xc3]);
        let (mut slot, plain) = (mxcsr, 0x1f80u32);
        let (mut rax, mut flags) = (rax, 0u64);
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), page, code.len());
            let mut x = _mm_set_epi64x(0, a as i64);
            asm!(
                "ldmxcsr [{slot}]",
                "call {f}",
                "stmxcsr [{slot}]",
                "ldmxcsr [{plain}]",
                f = in(reg) page,
                slot = in(reg) &mut slot,
                plain = in(reg) &plain,
                inout("xmm0") x,
                in("xmm1") _mm_set_epi64x(0, b as i64),
                inout("rax") rax,
                out("rcx") _,
                out("rdx") flags,
            );
            (_mm_cvtsi128_si64(x) as u64, rax, flags >> 8 & 0x45, slot)
        }
    }

    /// Runs an instruction of XMM0, XMM1 and XMM2 from `page` with MXCSR as given:
    /// XMM0's low 64 bits after, and MXCSR after (FMA, R234).
    pub fn three(page: *mut u8, instruction: &[u8], a: u64, b: u64, c: u64, mxcsr: u32) -> (u64, u32) {
        let mut code = instruction.to_vec();
        code.push(0xc3);
        let (mut slot, plain) = (mxcsr, 0x1f80u32);
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), page, code.len());
            let mut x = _mm_set_epi64x(0, a as i64);
            asm!(
                "ldmxcsr [{slot}]",
                "call {f}",
                "stmxcsr [{slot}]",
                "ldmxcsr [{plain}]",
                f = in(reg) page,
                slot = in(reg) &mut slot,
                plain = in(reg) &plain,
                inout("xmm0") x,
                in("xmm1") _mm_set_epi64x(0, b as i64),
                in("xmm2") _mm_set_epi64x(0, c as i64),
            );
            (_mm_cvtsi128_si64(x) as u64, slot)
        }
    }

    #[allow(dead_code)]
    fn unused(page: *mut u8, prefix: u8, op: u8, a: u64, b: u64, mxcsr: u32) -> (u64, u32) {
        let code = [prefix, 0x0f, op, 0xc1, 0xc3];
        let (mut slot, plain) = (mxcsr, 0x1f80u32);
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), page, code.len());
            let mut x = _mm_set_epi64x(0, a as i64);
            asm!(
                "ldmxcsr [{slot}]",
                "call {f}",
                "stmxcsr [{slot}]",
                "ldmxcsr [{plain}]",
                f = in(reg) page,
                slot = in(reg) &mut slot,
                plain = in(reg) &plain,
                inout("xmm0") x,
                in("xmm1") _mm_set_epi64x(0, b as i64),
            );
            (_mm_cvtsi128_si64(x) as u64, slot)
        }
    }
}

/// `xtask float check [MILLIONS]`, on an x86-64 Linux host: `src/cpu/soft.rs`
/// against the CPU's ADDSS, SUBSS, MULSS, DIVSS, SQRTSS and their SD forms, under
/// every rounding and each of MXCSR's two bits for denormals, on operands of every
/// kind: the result and the six flags.
pub fn float(args: &[String]) -> bool {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        use soft::Op;
        if args.first().map(String::as_str) != Some("check") {
            fail("float check [MILLIONS]");
        }
        let trials = args.get(1).and_then(|n| n.parse::<u64>().ok()).unwrap_or(100) * 1_000_000;
        let page = strings_cpu::page();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        // An operand of a format with `fraction` bits of fraction in `bits` bits: of
        // each kind in turn, with any fraction where the kind leaves it free.
        let operand = |r: u64, s: u64, bits: u32, fraction: u32| -> u64 {
            let top = (1u64 << (bits - 1 - fraction)) - 1;
            let mask = (1u64 << fraction) - 1;
            let sign = (r >> 60 & 1) << (bits - 1);
            let any = s & mask;
            sign | match r % 16 {
                0 => 0,
                1 => any.max(1),                                    // a denormal
                2 => 1,                                             // the smallest
                3 => mask,                                          // the largest denormal
                4 => 1 << fraction | if s & 1 == 0 { 0 } else { any }, // the smallest normal's exponent
                5 => (top - 1) << fraction | any,                   // the largest exponent
                6 => top << fraction,                               // infinity
                7 => top << fraction | 1 << (fraction - 1) | any,   // quiet
                8 => top << fraction | (any & (mask >> 1)).max(1),  // signalling
                9 => (top / 2) << fraction | any,                   // about one
                10 => ((top / 2).wrapping_add(s >> 40 & 63).wrapping_sub(32)) << fraction | any,
                11 => (s >> 20 & top).clamp(1, top - 1) << fraction | any & !0xff, // few low bits
                12 => (2 + (s >> 30) % 60) << fraction | any,       // small exponents: products and quotients go under
                13 => (top - 2 - (s >> 30) % 60) << fraction | any, // large ones: over
                _ => s & if bits == 32 { 0xffff_ffff } else { !0 },
            }
        };
        let ops = [(Op::Add, 0x58u8), (Op::Sub, 0x5c), (Op::Mul, 0x59), (Op::Div, 0x5e), (Op::Sqrt, 0x51)];
        let mut wrong = [[0u64; 5]; 2];
        let mut first: [[Option<String>; 5]; 2] = Default::default();
        for trial in 0..trials {
            let (r, s, t, u) = (next(), next(), next(), next());
            let double = trial & 1 == 1;
            let (bits, fraction) = if double { (64, 52) } else { (32, 23) };
            let (mut a, mut b) = (operand(r, s, bits, fraction), operand(t, u, bits, fraction));
            // Now and then the two nearly the same, so that they cancel.
            if r >> 50 & 15 == 0 {
                b = a ^ (u & 3) ^ ((u >> 2 & 1) << (bits - 1));
            }
            if r >> 54 & 31 == 0 {
                a = b;
            }
            let k = (r >> 40) as usize % 5;
            let (op, byte) = ops[k];
            let bit = |at: u32, n: u64| (t >> at & n) as u32;
            let mxcsr = 0x1f80 | bit(56, 3) << 13 | bit(58, 1) << 6 | bit(59, 1) << 15;
            let (cpu, after) = float_cpu::run(page, if double { 0xf2 } else { 0xf3 }, byte, a, b, mxcsr);
            let cpu = if double { cpu } else { cpu & 0xffff_ffff };
            let (model, flags) = if double {
                soft::double(op, a, b, mxcsr)
            } else {
                let (v, flags) = soft::single(op, a as u32, b as u32, mxcsr);
                (v as u64, flags)
            };
            if cpu != model || after & 63 != flags {
                wrong[double as usize][k] += 1;
                first[double as usize][k].get_or_insert_with(|| {
                    format!("{a:x} and {b:x} under MXCSR {mxcsr:04x}: the CPU's {cpu:x} with flags {:02x}; the function's {model:x} with {flags:02x}", after & 63)
                });
            }
        }
        let mut ok = true;
        for (d, width) in ["single", "double"].into_iter().enumerate() {
            for (k, (op, _)) in ops.iter().enumerate() {
                match &first[d][k] {
                    None => println!("{op:?}, {width}: the CPU's on every operand tried"),
                    Some(what) => {
                        ok = false;
                        println!("{op:?}, {width}: {} differ; the first: {what}", wrong[d][k]);
                    }
                }
            }
        }
        println!("{trials} tried in all");
        ok &= float_rest(page, trials, &operand, &mut next);
        // FMA (R234), where the host has it: the scalar forms, each order of
        // operands, added and subtracted, the product's sign as it is and turned.
        if std::arch::is_x86_feature_detected!("fma") {
            let mut wrong = [[0u64; 12]; 2];
            let mut first: [[Option<String>; 12]; 2] = Default::default();
            for trial in 0..trials {
                let (r, s, t, u, v, w) = (next(), next(), next(), next(), next(), next());
                let double = trial & 1 == 1;
                let (bits, fraction) = if double { (64, 52) } else { (32, 23) };
                let mut o = [operand(r, s, bits, fraction), operand(t, u, bits, fraction), operand(v, w, bits, fraction)];
                let (form, kind) = ((r >> 40) as usize % 3, (r >> 44) as usize % 4);
                let (minus_product, minus_addend) = (kind >= 2, kind % 2 == 1);
                // Which of the three is the addend, and which two are multiplied.
                let (xi, yi, zi) = [(0, 2, 1), (1, 0, 2), (1, 2, 0)][form];
                // Now and then the addend is the product, rounded, or next to it, of
                // either sign: so that the two cancel, wholly or nearly.
                if r >> 50 & 7 == 0 {
                    let product = if double { soft::double(Op::Mul, o[xi], o[yi], 0x1f80).0 } else { soft::single(Op::Mul, o[xi] as u32, o[yi] as u32, 0x1f80).0 as u64 };
                    o[zi] = (product ^ (w & 3)) ^ ((w >> 2 & 1) << (bits - 1));
                }
                let bit = |at: u32, n: u64| (t >> at & n) as u32;
                let mxcsr = 0x1f80 | bit(56, 3) << 13 | bit(58, 1) << 6 | bit(59, 1) << 15;
                // VEX of three bytes, the map 0F 38h, W for doubles, vvvv XMM1, 66h;
                // the opcode; XMM0 and XMM2.
                let op = 0x90 + 0x10 * form as u8 + [0x9, 0xb, 0xd, 0xf][kind];
                let (cpu, after) = float_cpu::three(page, &[0xc4, 0xe2, if double { 0xf1 } else { 0x71 }, op, 0xc2], o[0], o[1], o[2], mxcsr);
                let cpu = if double { cpu } else { cpu & 0xffff_ffff };
                let (model, flags) = soft::fused(bits, form as u32, minus_product, minus_addend, o, mxcsr);
                if cpu != model || after & 63 != flags {
                    let k = form * 4 + kind;
                    wrong[double as usize][k] += 1;
                    first[double as usize][k].get_or_insert_with(|| {
                        format!("{:x}, {:x} and {:x} under MXCSR {mxcsr:04x}: the CPU's {cpu:x} with flags {:02x}; the function's {model:x} with {flags:02x}", o[0], o[1], o[2], after & 63)
                    });
                }
            }
            for (d, width) in ["single", "double"].into_iter().enumerate() {
                for k in 0..12 {
                    let name = format!("{}{}", ["fmadd", "fmsub", "fnmadd", "fnmsub"][k % 4], ["132", "213", "231"][k / 4]);
                    match &first[d][k] {
                        None => println!("{name}, {width}: the CPU's on every operand tried"),
                        Some(what) => {
                            ok = false;
                            println!("{name}, {width}: {} differ; the first: {what}", wrong[d][k]);
                        }
                    }
                }
            }
        } else {
            println!("FMA: this host has not the instructions; not checked");
        }
        ok
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    fail(format_args!("float {args:?}: the arithmetic is the CPU's own, and this is not an x86-64 Linux host"))
}

/// The rest of `float check`: the smaller and the larger, the comparisons, COMISS and
/// UCOMISS, the conversions, and ROUND: each by its scalar instruction, the result (in
/// XMM0, in RAX or in the flags) and MXCSR's six flags against `soft.rs`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn float_rest(page: *mut u8, trials: u64, operand: &dyn Fn(u64, u64, u32, u32) -> u64, next: &mut dyn FnMut() -> u64) -> bool {
    const NAMES: [&str; 12] = ["min", "max", "cmp", "vcmp", "comi", "ucomi", "from a whole number", "to the other width", "to a whole number, rounded", "to a whole number, cut", "round", "(none)"];
    let mut wrong = [[0u64; 12]; 2];
    let mut first: [[Option<String>; 12]; 2] = Default::default();
    for trial in 0..trials {
        let (r, s, t, u) = (next(), next(), next(), next());
        let double = trial & 1 == 1;
        let (bits, fraction) = if double { (64u32, 52) } else { (32, 23) };
        let (a, mut b) = (operand(r, s, bits, fraction), operand(t, u, bits, fraction));
        if r >> 50 & 15 == 0 {
            b = a ^ (u & 3) ^ ((u >> 2 & 1) << (bits - 1));
        }
        let bit = |at: u32, n: u64| (t >> at & n) as u32;
        let mxcsr = 0x1f80 | bit(56, 3) << 13 | bit(58, 1) << 6 | bit(59, 1) << 15;
        let scalar = if double { 0xf2u8 } else { 0xf3 };
        let packed: &[u8] = if double { &[0x66] } else { &[] };
        let k = (r >> 40) as usize % 11;
        let byte = (u >> 8) as u8;
        let wide = u >> 16 & 1 != 0;
        // The instruction, what the CPU left that the model is to give, and the
        // model's. A result in XMM0 is its low `bits` bits.
        let low = |x: u64| if double { x } else { x & 0xffff_ffff };
        let rex: &[u8] = if wide { &[0x48] } else { &[] };
        let (code, model, flags, cpu_of): (Vec<u8>, u64, u32, fn((u64, u64, u64, u32)) -> u64) = match k {
            0 | 1 => {
                let (v, flags) = soft::min_max(bits, k == 1, a, b, mxcsr);
                ([&[scalar, 0x0f, if k == 1 { 0x5f } else { 0x5d }, 0xc1][..]].concat(), v, flags, |c| c.0)
            }
            2 => {
                let (holds, flags) = soft::compare(bits, byte as u32 & 7, a, b, mxcsr);
                (vec![scalar, 0x0f, 0xc2, 0xc1, byte & 7], if holds { !0 } else { 0 }, flags, |c| c.0)
            }
            3 => {
                // vcmpss / vcmpsd xmm0, xmm0, xmm1, byte: C5 FA/FB C2 C1 ib
                let (holds, flags) = soft::compare(bits, byte as u32 & 31, a, b, mxcsr);
                (vec![0xc5, if double { 0xfb } else { 0xfa }, 0xc2, 0xc1, byte & 31], if holds { !0 } else { 0 }, flags, |c| c.0)
            }
            4 | 5 => {
                let (eflags, flags) = soft::comi(bits, k == 5, a, b, mxcsr);
                ([packed, &[0x0f, if k == 5 { 0x2e } else { 0x2f }, 0xc1][..]].concat(), eflags, flags, |c| c.2)
            }
            6 => {
                // cvtsi2ss / cvtsi2sd xmm0, eax or rax; the whole number is the second operand's bits.
                let v = if wide { u as i64 } else { u as i32 as i64 };
                let v = if u >> 20 & 3 == 0 { v >> (u >> 24 & 31) } else { v };
                let (x, flags) = soft::from_integer(bits, if wide { v } else { v as i32 as i64 }, mxcsr);
                return_rax(&mut b, v as u64);
                ([&[scalar][..], rex, &[0x0f, 0x2a, 0xc0]].concat(), x, flags, |c| c.0)
            }
            7 => {
                // cvtss2sd / cvtsd2ss xmm0, xmm1: the other width comes out.
                let (x, flags) = soft::convert(if double { 32 } else { 64 }, b, mxcsr);
                (vec![scalar, 0x0f, 0x5a, 0xc1], x, flags, |c| c.0)
            }
            8 | 9 => {
                let (v, flags) = soft::integer(bits, b, if wide { 64 } else { 32 }, k == 9, mxcsr);
                ([&[scalar][..], rex, &[0x0f, if k == 9 { 0x2c } else { 0x2d }, 0xc1]].concat(), v, flags, |c| c.1)
            }
            _ => {
                let (x, flags) = soft::round(bits, b, byte as u32 & 15, mxcsr);
                (vec![0x66, 0x0f, 0x3a, if double { 0x0b } else { 0x0a }, 0xc1, byte & 15], x, flags, |c| c.0)
            }
        };
        // What goes into RAX: the whole number for a conversion from one.
        let rax = if k == 6 { b } else { 0x5a5a_5a5a_5a5a_5a5a };
        let b_in = if k == 6 { 0 } else { b };
        let left = float_cpu::any(page, &code, a, b_in, rax, mxcsr);
        let cpu = cpu_of(left);
        // A result in XMM0 of the format's width; of the other for the conversion
        // between widths; a comparison's is all ones or none in that width.
        let (cpu, model) = match k {
            7 => if double { (cpu & 0xffff_ffff, model) } else { (cpu, model) },
            4 | 5 | 8 | 9 => (cpu, model),
            _ => (low(cpu), low(model)),
        };
        if cpu != model || left.3 & 63 != flags {
            let d = double as usize;
            wrong[d][k] += 1;
            first[d][k].get_or_insert_with(|| format!("{a:x} and {b:x} under MXCSR {mxcsr:04x}, byte {byte:02x}, wide {wide}: the CPU's {cpu:x} with flags {:02x}; the function's {model:x} with {flags:02x}", left.3 & 63));
        }
    }
    let mut ok = true;
    for (d, width) in ["single", "double"].into_iter().enumerate() {
        for k in 0..11 {
            match &first[d][k] {
                None => println!("{}, {width}: the CPU's on every operand tried", NAMES[k]),
                Some(what) => {
                    ok = false;
                    println!("{}, {width}: {} differ; the first: {what}", NAMES[k], wrong[d][k]);
                }
            }
        }
    }
    ok
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn return_rax(slot: &mut u64, v: u64) {
    *slot = v;
}
