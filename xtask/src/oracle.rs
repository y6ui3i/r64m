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
//! With `-x` a line also has MXCSR, without its six status bits (r64m does not keep
//! them yet), and each XMM register that is not what it was on the line before, as
//! `X3=high:low`. They start as the kernel starts them: MXCSR 1F80h and every
//! register zero.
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

    pub fn run(program: &str, floats: bool) -> i32 {
        let path = CString::new(program).unwrap();
        let mut status: c_int = 0;
        let mut r = [0u64; 27];
        let mut f = Floats([0; 512]);
        // What was printed of MXCSR and of each XMM register last.
        let mut seen = Floats([0; 512]);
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
            loop {
                // The first bytes of the instruction about to run, to know a PUSHF
                // or a SYSCALL.
                let code = ptrace(PEEKTEXT, pid, r[RIP], nothing) as u64;
                let (mut b0, mut b1) = (code as u8, (code >> 8) as u8);
                if b0 == 0x66 || b0 & 0xf0 == 0x40 {
                    b0 = b1;
                    b1 = (code >> 16) as u8;
                }
                ptrace(SINGLESTEP, pid, nothing, nothing);
                waitpid(pid, &mut status, 0);
                // Ended, by itself or by a signal.
                if status & 0x7f == 0 || ((status & 0x7f) + 1) as i8 >> 1 > 0 {
                    break;
                }
                let signal = status >> 8 & 0xff;
                if signal != SIGTRAP {
                    let _ = out.flush();
                    eprintln!("xtask step: signal {signal}");
                    kill(pid, SIGKILL);
                    break;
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
                    if f.mxcsr() & 0xffc0 != seen.mxcsr() & 0xffc0 {
                        let _ = write!(out, " MXCSR={:04X}", f.mxcsr() & 0xffc0);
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
                let _ = out.write_all(b"\n");
            }
            let _ = out.flush();
        }
        0
    }
}

/// `xtask step [-x] PROGRAM`: the program's trace on this machine's own CPU.
pub fn step(args: &[String]) -> ! {
    let floats = args.first().is_some_and(|a| a == "-x");
    let [program] = &args[floats as usize..] else { fail("step [-x] PROGRAM") };
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    std::process::exit(step::run(program, floats));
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
