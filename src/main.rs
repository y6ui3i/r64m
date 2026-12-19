//! r64m: an x86-64 emulator with a JIT for arm64 hosts. A rebuild of g64m in Rust.
//!
//! So far: the memory of a program without a kernel (`mem`). Nothing runs yet.

mod cpu;
mod elf;
mod jit;
// Some of it waits for the calls that map and unmap.
#[allow(dead_code)]
mod mem;
mod profile;
mod sys;
mod vdso;

use std::io::Write;

/// What `r64m` says of itself.
fn banner() -> String {
    format!(
        "r64m {}: a rebuild of g64m in Rust; runs static programs, interpreted",
        env!("CARGO_PKG_VERSION")
    )
}

/// How the JIT was asked for: the same for every thread of the guest's.
#[derive(Clone, Copy)]
struct Mode {
    jit: bool,
    check: bool,
    /// The number asked for, or none: `Jit::settling`.
    hot: Option<u8>,
}

static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();

/// Whether each fault handed to the guest is said (`--faults`).
static SAY_FAULTS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How far the guest went in one step.
enum Went {
    Next,
    /// To a SYSCALL, which is to be answered.
    Syscall,
    /// Nowhere: a signal waits to be delivered first.
    Signal,
}

/// The guest goes on by one step: an instruction of the interpreter's, or as far as
/// blocks take it.
fn one(c: &mut cpu::Cpu, mem: &mut mem::Mem, blocks: &mut Option<jit::run::Jit>) -> Result<Went, cpu::Stop> {
    // A tracer's single step is one instruction of the interpreter's (R140).
    let stepping = sys::stepping();
    match blocks {
        _ if stepping && c.kick != 0 => Ok(Went::Signal),
        _ if stepping => cpu::step(c, mem).map(|step| match step {
            cpu::Step::Next => Went::Next,
            cpu::Step::Syscall => Went::Syscall,
        }),
        None if c.kick != 0 => Ok(Went::Signal),
        None => cpu::step(c, mem).map(|step| match step {
            cpu::Step::Next => Went::Next,
            cpu::Step::Syscall => Went::Syscall,
        }),
        Some(blocks) => match blocks.run(c, mem) {
            jit::run::Event::Syscall => Ok(Went::Syscall),
            jit::run::Event::Signal => Ok(Went::Signal),
            jit::run::Event::Stop(stop) => Err(stop),
            jit::run::Event::Differs(what) => {
                eprintln!("r64m: --jit-check: {what}");
                std::process::exit(3);
            }
        },
    }
}

/// The guest cannot go on as it is: a fault of its own. If it has a handler for the
/// signal that is, the handler is entered and it goes on there; if not, it ends, with
/// what stopped it said and as that signal ends a process (ADR 0019, point 2).
fn stopped(stop: cpu::Stop, c: &mut cpu::Cpu, mem: &mut mem::Mem, system: &mut sys::Sys) {
    // Each fault that is about to be the guest's, said (`--faults`): a tool for
    // finding one that should not have been.
    if SAY_FAULTS.load(std::sync::atomic::Ordering::Relaxed) {
        if let cpu::Stop::Fault(f) = &stop {
            eprintln!("r64m: fault: thread {}, at {:#x}, {:?} of {:#x}: {}", sys::thread_number(), c.rip, f.access, f.addr, mem.say(f.addr));
        }
    }
    if sys::fault(c, mem, system, &stop) {
        return;
    }
    let what = match &stop {
        cpu::Stop::Fault(f) => format!("{:?} of {:#x} that is not allowed", f.access, f.addr),
        cpu::Stop::Divide => "a division that cannot be done".to_string(),
        cpu::Stop::Simd(_) => "a floating-point exception of SSE that MXCSR does not mask".to_string(),
        cpu::Stop::X87(_) => "a floating-point exception of the x87 that its control word does not mask".to_string(),
        cpu::Stop::Undefined => {
            // The bytes, so that an instruction r64m's CPU has not is known for
            // what it is (ADR 0022, point 6).
            let bytes: Vec<String> = (0..8).map_while(|i| mem.read::<1>(c.rip + i).ok()).map(|b| format!("{:02X}", b[0])).collect();
            format!("not an instruction{}: {}", if cpu::v1() { " of the CPU r64m is asked to be (--cpu=v1)" } else { "" }, bytes.join(" "))
        }
        cpu::Stop::Protection => "an instruction the CPU refuses".to_string(),
        cpu::Stop::NotWritten(bytes) => format!("an instruction not written yet: {bytes}"),
        cpu::Stop::Breakpoint => "a breakpoint (INT3) that nothing handles".to_string(),
        cpu::Stop::Again => unreachable!("an instruction to be run again is run again where it stands"),
    };
    eprintln!("r64m: at {:#x} after {} instructions: {what}", c.rip, c.steps);
    if matches!(stop, cpu::Stop::Protection) {
        // A C library ends `abort` so: what is on the stack says who called it.
        let words: Vec<String> = (0..24).filter_map(|i| mem.read::<8>(c.reg[cpu::RSP] + 8 * i).ok()).map(|w| format!("{:x}", u64::from_le_bytes(w))).collect();
        eprintln!("r64m: thread {}, on its stack: {}", sys::thread_number(), words.join(" "));
    }
    sys::process_ends(mem, system);
    sys::die_of(&stop)
}

/// A thread of the guest's other than its first (ADR 0019): the same loop, with the
/// thread's own registers, its own handle on the memory, and its own blocks.
fn thread(mut c: cpu::Cpu, mut mem: mem::Mem, mut system: sys::Sys) {
    let mode = *MODE.get().expect("set before any thread is started");
    let mut blocks = mode.jit.then(|| {
        mode.hot.map_or_else(|| jit::run::Jit::settling(mode.check), |hot| jit::run::Jit::new(mode.check, hot)).unwrap_or_else(|e| fail(format_args!("no memory for a thread's generated code: {e}")))
    });
    sys::attend(&mut c);
    sys::begun(&mut c, &mut mem, &mut system);
    loop {
        mem.sync();
        let stepping = sys::stepping();
        match one(&mut c, &mut mem, &mut blocks) {
            Ok(Went::Next) => {
                if stepping {
                    sys::stepped(&mut c, &mut mem, &mut system, false);
                }
            }
            Ok(Went::Signal) => sys::deliver(&mut c, &mut mem, &mut system),
            Ok(Went::Syscall) => {
                match sys::call(&mut c, &mut mem, &mut system) {
                    // The one thread of a child of CLONE_VM (R161): the process ends
                    // by the host's own call, past r64m's leaving, whose buffers and
                    // caches are its parent's too.
                    Some(sys::Exit::Group(code) | sys::Exit::Thread(code)) if system.alone => {
                        sys::process_ends(&mut mem, &system);
                        sys::end_alone(code)
                    }
                    Some(sys::Exit::Group(code)) => {
                        sys::process_ends(&mut mem, &system);
                        jit::cache::save();
                        std::process::exit(code)
                    }
                    // Its code is nobody's: a process ends with its first thread's.
                    Some(sys::Exit::Thread(code)) => {
                        sys::thread_ends(&mut mem, &system, code);
                        return;
                    }
                    None => {}
                }
                // A child traced from its start stops first after the call that
                // made it (R186).
                sys::begun(&mut c, &mut mem, &mut system);
                if stepping {
                    sys::stepped(&mut c, &mut mem, &mut system, true);
                }
            }
            Err(stop) => stopped(stop, &mut c, &mut mem, &mut system),
        }
        // What a call, or a tracer at a stop, changed of the guest's memory: blocks
        // made from it are forgotten.
        if let (Some((start, end)), Some(blocks)) = (system.changed.take(), &mut blocks) {
            blocks.guest_changed(start, end, &mut mem);
        }
    }
}

/// r64m's own environment, as the guest's.
fn environment() -> Vec<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    std::env::vars_os()
        .filter(|(k, _)| k != "R64M_CACHE" && k != "R64M_CPU")
        .map(|(k, v)| [k.as_bytes(), b"=", v.as_bytes()].concat())
        .collect()
}

/// The program a file that begins with "#!" names on its first line, and the one
/// argument that may follow it.
fn shebang(img: &[u8]) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let line = img.strip_prefix(b"#!")?;
    let line = line.split(|&b| b == b'\n').next()?.trim_ascii();
    let (program, rest) = match line.iter().position(|&b| b == b' ' || b == b'\t') {
        Some(i) => (&line[..i], line[i + 1..].trim_ascii()),
        None => (line, &[][..]),
    };
    if program.is_empty() {
        return None;
    }
    Some((program.to_vec(), (!rest.is_empty()).then(|| rest.to_vec())))
}

/// A path given as bytes, as the kernel takes it.
fn as_path(bytes: &[u8]) -> &std::path::Path {
    use std::os::unix::ffi::OsStrExt;
    std::path::Path::new(std::ffi::OsStr::from_bytes(bytes))
}

fn fail(what: std::fmt::Arguments) -> ! {
    eprintln!("r64m: {what}");
    std::process::exit(2)
}

/// One line of a trace: the registers and flags after an instruction, in the form of
/// g64m's `--trace` and of the oracle that single-steps the real CPU.
fn trace_line(out: &mut impl Write, c: &cpu::Cpu) -> std::io::Result<()> {
    const NAMES: [&str; 16] = [
        "RAX", "RCX", "RDX", "RBX", "RSP", "RBP", "RSI", "RDI", "R8", "R9", "R10", "R11", "R12",
        "R13", "R14", "R15",
    ];
    write!(out, "RIP={:016X}", c.rip)?;
    for (name, v) in NAMES.iter().zip(c.reg) {
        write!(out, " {name}={v:016X}")?;
    }
    write!(out, " F={:08X}", c.rflags)
}

/// What `--trace-xmm` adds to a line: MXCSR without its six status bits (with
/// `--trace-ymm`, with them), and each XMM
/// register as `X3=high:low`, each only when it is not what it was on the line before.
struct SeenXmm {
    mxcsr: u32,
    xmm: [u64; 32],
    /// With `--trace-ymm`: the upper 128 bits of each YMM register as last written,
    /// `Y3=high:low`, after the XMM registers.
    ymm: Option<[u64; 32]>,
}

impl SeenXmm {
    fn line(&mut self, out: &mut impl Write, c: &cpu::Cpu) -> std::io::Result<()> {
        // MXCSR without its six flags; with `--trace-ymm`, whole (R116).
        let shown = c.mxcsr & if self.ymm.is_some() { 0xffff } else { 0xffc0 };
        if shown != self.mxcsr {
            self.mxcsr = shown;
            write!(out, " MXCSR={:04X}", self.mxcsr)?;
        }
        for i in 0..16 {
            let (lo, hi) = (c.xmm[i * 2], c.xmm[i * 2 + 1]);
            if (lo, hi) != (self.xmm[i * 2], self.xmm[i * 2 + 1]) {
                (self.xmm[i * 2], self.xmm[i * 2 + 1]) = (lo, hi);
                write!(out, " X{i}={hi:016X}:{lo:016X}")?;
            }
        }
        if let Some(seen) = &mut self.ymm {
            for i in 0..16 {
                let (lo, hi) = (c.ymm[i * 2], c.ymm[i * 2 + 1]);
                if (lo, hi) != (seen[i * 2], seen[i * 2 + 1]) {
                    (seen[i * 2], seen[i * 2 + 1]) = (lo, hi);
                    write!(out, " Y{i}={hi:016X}:{lo:016X}")?;
                }
            }
        }
        Ok(())
    }
}

/// When r64m began, for the account a process gives as it ends (`R64M_ACCOUNT`).
static BEGAN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// With `R64M_ACCOUNT` set to a file, one line added to it as the process ends (R079):
/// the program, the time from start to end, making blocks and in generated code (in
/// microseconds), the blocks made, the guest's instructions translated, the
/// instructions run, and how many of those ran in blocks (R121). Written with one call, so that the lines of processes that
/// end together are not mixed.
fn account(program: &str, blocks: Option<&jit::run::Jit>, steps: u64) {
    let Some(file) = std::env::var_os("R64M_ACCOUNT") else { return };
    let whole = BEGAN.get().map_or(0, |t| t.elapsed().as_micros());
    let (making, running, made, translated, in_blocks) = blocks.map_or((0, 0, 0, 0, 0), |b| (b.stats.making / 1000, b.stats.running / 1000, b.stats.blocks, b.stats.translated, b.stats.in_blocks));
    let line = format!("{program} {whole} {making} {running} {made} {translated} {steps} {in_blocks}\n");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
        let _ = f.write_all(line.as_bytes());
    }
}

fn main() {
    let _ = BEGAN.set(std::time::Instant::now());
    // The arguments are bytes, as the kernel gives them: a program's arguments and
    // its path need not be UTF-8 (R173, seen with Python's own tests). r64m's own
    // options, the ones before the program, are text.
    use std::os::unix::ffi::OsStringExt;
    let mut rest: Vec<Vec<u8>> = std::env::args_os().map(|a| a.into_vec()).collect();
    // Started by the kernel for an x86-64 program (registered with `binfmt_misc`
    // under this name, with the flag that keeps the program's own first argument:
    // R049): what follows is the program's path, the first argument it was given,
    // and the rest. No option can be given this way: it is the JIT, as with
    // nothing said, and quiet.
    let by_kernel = as_path(&rest.remove(0)).file_name().is_some_and(|n| n == "r64m-binfmt");
    if by_kernel && rest.len() >= 2 {
        let path = rest.remove(0);
        let name = rest.remove(0);
        rest.splice(0..0, [b"--quiet".to_vec(), b"--argv0".to_vec(), name, path]);
    }
    let options = rest.iter().take_while(|a| a.starts_with(b"--") && *a != b"--argv0").count();
    let mut args: Vec<String> = rest.drain(..options).map(|a| String::from_utf8_lossy(&a).into_owned()).collect();
    // The options as they were given, for a program that starts another (`execve`
    // is r64m started again with them, ADR 0017).
    let mut own_options: Vec<String> = args.iter().take_while(|a| a.starts_with("--") && *a != "--argv0").cloned().collect();
    // Where translations are kept from one process to the next (ADR 0021): named by
    // `R64M_CACHE` to the first r64m, which the guest is not shown, and by the option
    // to every r64m a program starts.
    let cache = args.iter().take_while(|a| a.starts_with("--")).position(|a| a.starts_with("--cache=")).map(|i| args.remove(i)["--cache=".len()..].to_string());
    // The filters of calls a program had when it started this one (R139): not the
    // options' to carry on, but what the program has then.
    let seccomp = args.iter().take_while(|a| a.starts_with("--")).position(|a| a.starts_with("--seccomp=")).map(|i| args.remove(i)["--seccomp=".len()..].to_string());
    // RLIMIT_DATA and RLIMIT_AS as the program that started this one had them
    // (R159): not the options' to carry on.
    let limits = args.iter().take_while(|a| a.starts_with("--")).position(|a| a.starts_with("--limits=")).map(|i| args.remove(i)["--limits=".len()..].to_string());
    // Started by a traced `execve` (R140): not the options' to carry on.
    let traced = args.iter().take_while(|a| a.starts_with("--")).position(|a| a == "--traced" || a.starts_with("--traced=")).map(|i| args.remove(i));
    own_options.retain(|o| o != "--traced" && !o.starts_with("--traced="));
    // A copy of the descriptor the program was named by, which r64m is to close
    // before the program's first instruction (R177): not the options' to carry on.
    let close = args.iter().take_while(|a| a.starts_with("--")).position(|a| a.starts_with("--close=")).map(|i| args.remove(i));
    let close: Option<i32> = close.and_then(|a| a["--close=".len()..].parse().ok());
    own_options.retain(|o| !o.starts_with("--close="));
    // The descriptor of the cache shared through the process tree (R183): not the
    // options' to carry on, but what this process has.
    let shared = args.iter().take_while(|a| a.starts_with("--")).position(|a| a.starts_with("--shared=")).map(|i| args.remove(i));
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    let shared: Option<i32> = shared.and_then(|a| a["--shared=".len()..].parse().ok());
    own_options.retain(|o| !o.starts_with("--shared="));
    own_options.retain(|o| !o.starts_with("--seccomp="));
    own_options.retain(|o| !o.starts_with("--limits="));
    let cache = cache.or_else(|| {
        let dir = std::env::var("R64M_CACHE").ok().filter(|d| !d.is_empty())?;
        own_options.insert(0, format!("--cache={dir}"));
        Some(dir)
    });
    // The CPU r64m is: an Ivy Bridge, or with `--cpu=v1` what it was until R120
    // (ADR 0022, point 5). Named by `R64M_CPU` to the first r64m, as the cache is.
    let cpu = args.iter().take_while(|a| a.starts_with("--")).position(|a| a.starts_with("--cpu=")).map(|i| args.remove(i)["--cpu=".len()..].to_string());
    let cpu = cpu.or_else(|| {
        let name = std::env::var("R64M_CPU").ok().filter(|n| !n.is_empty())?;
        own_options.insert(0, format!("--cpu={name}"));
        Some(name)
    });
    match cpu.as_deref() {
        None | Some("ivybridge") => {}
        Some("v1") => cpu::V1.store(true, std::sync::atomic::Ordering::Relaxed),
        // In the making (R233, R239): the instructions a Haswell added and its
        // CPUID; the translator leaves what is new to the interpreter.
        Some("haswell") => cpu::HASWELL.store(true, std::sync::atomic::Ordering::Relaxed),
        Some(other) => fail(format_args!("--cpu={other}: r64m is `ivybridge` (as it is without the option) or `v1`, whole; `haswell` is in the making")),
    }
    // For measuring: how often an address is arrived at before its block is made.
    let jit_hot = args.iter().take_while(|a| a.starts_with("--")).position(|a| a.starts_with("--jit-hot=")).map(|i| args.remove(i));
    let jit_hot: Option<u8> = jit_hot.and_then(|a| a["--jit-hot=".len()..].parse().ok());
    // The options, in any order, before the program.
    let mut option = |name: &str| {
        let found = args.iter().take_while(|a| a.starts_with("--")).position(|a| a == name);
        found.map(|i| args.remove(i)).is_some()
    };
    let count = option("--count");
    let jit_check = option("--jit-check");
    let jit_stats = option("--jit-stats");
    // Each system call said as it is made and as it answers (src/sys.rs).
    if option("--quiet") {
        sys::QUIET.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if option("--copy-files") {
        sys::COPY_FILES.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if option("--faults") {
        SAY_FAULTS.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if option("--calls") {
        sys::SAY_CALLS.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // What each thread's blocks hold, said as they grow (src/jit/run.rs).
    if std::env::var_os("R64M_TOGETHER").is_some() {
        jit::run::APART.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    if option("--jit-memory") {
        jit::run::SAY_MEMORY.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // Where r64m's own time goes: a sampler (src/profile.rs).
    let profile = option("--profile");
    // What the interpreter still ran, by instruction: for deciding what to translate.
    let jit_why = option("--jit-why");
    // For measuring: counters in generated code, and what ran by kind (R076).
    // Generated code looks at an address before it uses it (ADR 0024). Handed on
    // to the programs this one starts, as every option before the program is.
    if option("--strict-memory") {
        jit::translate::STRICT.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if option("--jit-count") {
        jit::translate::COUNTING.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // For the tests: every block made the first time its address is arrived at.
    let jit_now = option("--jit-now");
    // For measuring: every block with ordered loads and stores, as a process with
    // more than one thread has them.
    let jit_ordered = option("--jit-ordered");
    // The JIT is what r64m runs a program by, with nothing said (since 2026-11-27:
    // until then it was asked for with `--jit`, which is still taken). The
    // interpreter alone is asked for with `--interpret`; a trace is the
    // interpreter's.
    let asked_jit = option("--jit") || jit_check;
    let interpret = option("--interpret");
    // The table's rows, for the tests that hold each to the real machine (R103).
    if args.first().is_some_and(|a| a == "--rows") {
        print!("{}", cpu::rows());
        return;
    }
    let trace_ymm = args.first().is_some_and(|a| a == "--trace-ymm");
    let trace_xmm = trace_ymm || args.first().is_some_and(|a| a == "--trace-xmm");
    let trace = trace_xmm || args.first().is_some_and(|a| a == "--trace");
    if trace {
        args.remove(0);
    }
    // An option r64m does not know is taken for the program, as it always was.
    let mut args: Vec<Vec<u8>> = args.into_iter().map(String::into_bytes).chain(rest).collect();
    if asked_jit && interpret {
        fail(format_args!("--interpret and --jit: one or the other"));
    }
    if asked_jit && trace {
        fail(format_args!("a trace is of the interpreter: not with --jit"));
    }
    let jit = !interpret && !trace;
    // The count of instructions kept whole only where something reads it (R083).
    if count || jit_check || jit_stats || trace || interpret
        || jit::translate::COUNTING.load(std::sync::atomic::Ordering::Relaxed)
        || std::env::var_os("R64M_ACCOUNT").is_some()
    {
        cpu::COUNT.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // The name the program is given for itself, if it is not to be its path: as
    // `execve` hands it on.
    let mut argv0 = None;
    if args.first().is_some_and(|a| a == b"--argv0") && args.len() >= 2 {
        args.remove(0);
        argv0 = Some(args.remove(0));
    }
    let mut seen = SeenXmm { mxcsr: 0x1f80, xmm: [0; 32], ymm: trace_ymm.then_some([0; 32]) };
    let mut mem = mem::Mem::reserve()
        .unwrap_or_else(|e| fail(format_args!("the host gave no address space for the guest: {e}")));
    let Some(path) = args.first() else {
        println!("{}", banner());
        println!(
            "guest memory: 2^{} bytes reserved, host pages of {} KB",
            mem.size().trailing_zeros(),
            mem.host_page() / 1024
        );
        println!("usage: r64m [--cpu=v1] [--count] [--interpret | --jit-check] [--jit-now] [--strict-memory] [--jit-stats] [--jit-memory] [--calls] [--faults] [--quiet] [--profile] [--trace | --trace-xmm | --trace-ymm] program [arguments]");
        return;
    };
    // The process's name is the program's, as the kernel gives it at `execve`: r64m
    // started again by its own path was `exe` to `ps`, `pidof` and `/proc` (R094,
    // seen with HAProxy).
    #[cfg(target_os = "linux")]
    {
        let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
        let mut bytes = [0u8; 16];
        let n = name.len().min(15);
        bytes[..n].copy_from_slice(&name[..n]);
        unsafe { libc::prctl(libc::PR_SET_NAME, bytes.as_ptr()) };
    }

    let shown = |p: &[u8]| String::from_utf8_lossy(p).into_owned();
    let mut img = elf::File::open(as_path(path)).unwrap_or_else(|e| fail(format_args!("{}: {e}", shown(path))));
    // A file that begins with "#!" names the program that is to run it: that one is
    // loaded, with its one argument if it has one, and then the file's own name.
    let mut args = args.clone();
    for _ in 0..4 {
        let Some((program, argument)) = shebang(&img) else { break };
        if let Some(argument) = argument {
            args.insert(0, argument);
        }
        args.insert(0, program);
        argv0 = None;
        img = elf::File::open(as_path(&args[0])).unwrap_or_else(|e| fail(format_args!("{}: {e}", shown(&args[0]))));
    }
    let path = &shown(&args[0]);
    let path_bytes = args[0].clone();
    // Where no directory is named, the cache is the tree's own, in memory (R183);
    // `R64M_CACHE=off`, none.
    if jit && !jit_check && !jit::translate::COUNTING.load(std::sync::atomic::Ordering::Relaxed) {
        match cache.as_deref() {
            Some("off") => {}
            Some(dir) => jit::cache::open(std::path::Path::new(dir), as_path(&path_bytes)),
            #[cfg(target_os = "linux")]
            None => jit::cache::open_shared(shared, as_path(&path_bytes)),
            #[cfg(not(target_os = "linux"))]
            None => {}
        }
    }
    // A shared cache handed on that is not used is not left to the guest.
    #[cfg(target_os = "linux")]
    if let Some(fd) = shared
        && jit::cache::shared_fd() != Some(fd)
    {
        unsafe { libc::close(fd) };
    }
    // (With `--copy-files` a file's bytes are copied as they were before R053.)
    let copy = sys::COPY_FILES.load(std::sync::atomic::Ordering::Relaxed);
    let mut loaded = if copy { elf::load(&mut mem, &img) } else { elf::load_file(&mut mem, &img) }.unwrap_or_else(|e| fail(format_args!("{path}: {e}")));
    // A program that names an interpreter begins there (ADR 0017).
    let mut entry = loaded.entry;
    if let Some(name) = elf::interpreter(&img) {
        let name = String::from_utf8_lossy(&name).into_owned();
        let img = elf::File::open(&name).unwrap_or_else(|e| fail(format_args!("{path}: its interpreter {name}: {e}")));
        entry = if copy { elf::load_interpreter(&mut mem, &img, &mut loaded) } else { elf::load_interpreter_file(&mut mem, &img, &mut loaded) }
            .unwrap_or_else(|e| fail(format_args!("{name}: {e}")));
    }
    // The program's file is looked at no more: its mapping in r64m is given back.
    drop(img);
    let mut guest_args: Vec<&[u8]> = args.iter().map(|a| a.as_slice()).collect();
    if let Some(name) = &argv0 {
        guest_args[0] = name.as_slice();
    }
    // The environment is r64m's own, but for a trace: the real CPU's traces were
    // taken with none, and the stack pointer is in every line.
    let own_env: Vec<Vec<u8>> = if trace { Vec::new() } else { environment() };
    let guest_env: Vec<&[u8]> = own_env.iter().map(|e| e.as_slice()).collect();
    let rsp = elf::first_stack(&mut mem, &loaded, &path_bytes, &guest_args, &guest_env)
        .unwrap_or_else(|e| fail(format_args!("{path}: {e}")));

    // Where the arguments lie, for /proc/self/cmdline (R155): from the first's
    // start to past the last's end.
    let args_at = {
        let argc = mem.read_u64(rsp).unwrap_or(0);
        let first = mem.read_u64(rsp + 8).unwrap_or(0);
        let mut end = if argc == 0 { first } else { mem.read_u64(rsp + 8 * argc).unwrap_or(first) };
        while argc != 0 && mem.read_u8(end).is_ok_and(|b| b != 0) {
            end += 1;
        }
        (first, if argc == 0 { first } else { end + 1 })
    };
    let mut c = cpu::Cpu::new(entry, rsp);
    c.rep_whole = !trace;
    let mut system = sys::Sys::new(if trace { sys::Output::Nowhere } else { sys::Output::Host }, loaded.brk);
    // Itself, for `execve`: on Linux by the link the kernel keeps, which is r64m in
    // whatever container this is; its path is that of another's files (R049).
    system.exe = if cfg!(target_os = "linux") {
        "/proc/self/exe".to_string()
    } else {
        std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "/proc/self/exe".to_string())
    };
    system.set_auxv(elf::aux_vector(&mem, rsp));
    system.options = own_options;
    system.args_at = args_at;
    if let Some(text) = &limits {
        if !system.set_limits(text) {
            fail(format_args!("--limits=: not four numbers"));
        }
    }
    if let Some(text) = &seccomp {
        system.seccomp = sys::seccomp::Seccomp::from_text(text).unwrap_or_else(|| fail(format_args!("--seccomp=: not a list of filters")));
    }
    system.program = std::fs::canonicalize(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| path.clone());
    let mut lines = std::io::BufWriter::new(std::io::stdout().lock());
    // The handler of faults, whatever runs the guest: r64m's own reads and writes of
    // the guest's memory are ones the host may refuse (R151), and the interpreter
    // makes them too.
    jit::handle_faults().unwrap_or_else(|e| fail(format_args!("the handler of faults: {e}")));
    let mut blocks = if jit {
        // With the check every repetition is a step, as the check counts them.
        c.rep_whole = !jit_check;
        let hot = if jit_now { Some(1) } else { jit_hot };
        let mut made = hot.map_or_else(|| jit::run::Jit::settling(jit_check), |hot| jit::run::Jit::new(jit_check, hot))
            .unwrap_or_else(|e| fail(format_args!("no memory for generated code: {e}")));
        if jit_why {
            made.why = Some(Default::default());
            made.why_stood = Some(Default::default());
        }
        made.timed = jit_stats || std::env::var_os("R64M_ACCOUNT").is_some();
        made.ordered = jit_ordered;
        Some(made)
    } else {
        None
    };
    if profile {
        profile::start().unwrap_or_else(|e| fail(format_args!("--profile: {e}")));
    }
    MODE.set(Mode { jit, check: jit_check, hot: if jit_now { Some(1) } else { jit_hot } }).ok();
    system.thread = Some(thread);
    sys::attend(&mut c);
    // A program started by a traced `execve` stops for its tracer before its first
    // instruction (R140).
    if let Some(traced) = traced {
        sys::exec_stop(&mut c, &mut mem, &mut system, traced.strip_prefix("--traced=").unwrap_or(""));
    }
    #[cfg(target_os = "linux")]
    sys::close_what_was_closed();
    if let Some(fd) = close {
        unsafe { libc::close(fd) };
    }
    let code = loop {
        mem.sync();
        let stepping = sys::stepping();
        match one(&mut c, &mut mem, &mut blocks) {
            Ok(Went::Next) => {
                if stepping {
                    sys::stepped(&mut c, &mut mem, &mut system, false);
                }
            }
            Ok(Went::Signal) => sys::deliver(&mut c, &mut mem, &mut system),
            Ok(Went::Syscall) => {
                // The exit that ends a program is not a line of the trace: there is
                // nothing after it to show.
                match sys::call(&mut c, &mut mem, &mut system) {
                    Some(sys::Exit::Group(code)) => break code,
                    // The first thread ends and others go on: only it ends, and the
                    // process with the last of them, as the kernel has it.
                    Some(sys::Exit::Thread(code)) if sys::threads_started() => sys::end_thread(&mut mem, &system, code),
                    Some(sys::Exit::Thread(code)) => break code,
                    None => {}
                }
                // A child traced from its start stops first after the call that
                // made it (R186).
                sys::begun(&mut c, &mut mem, &mut system);
                if stepping {
                    sys::stepped(&mut c, &mut mem, &mut system, true);
                }
            }
            Err(stop) => {
                // An instruction that did a part of its work before it faulted (a
                // gather, R237): the real machine, stepped, stops there first with
                // RF set, and the fault comes when it goes on. The trace has that
                // line.
                if std::mem::take(&mut c.partly) && trace {
                    c.rflags |= cpu::RF;
                    let mut line = trace_line(&mut lines, &c);
                    if trace_xmm {
                        line = line.and_then(|()| seen.line(&mut lines, &c));
                    }
                    line.and_then(|()| writeln!(lines)).unwrap_or_else(|e| fail(format_args!("the trace: {e}")));
                    c.rflags &= !cpu::RF;
                }
                lines.flush().ok();
                stopped(stop, &mut c, &mut mem, &mut system);
            }
        }
        // Blocks made from pages a call unmapped, mapped over or protected otherwise
        // are of what is no longer there (ADR 0016, point 2); and of what a tracer
        // wrote at a stop (R140).
        if let (Some((start, end)), Some(blocks)) = (system.changed.take(), &mut blocks) {
            blocks.guest_changed(start, end, &mut mem);
        }
        if trace {
            let mut line = trace_line(&mut lines, &c);
            if trace_xmm {
                line = line.and_then(|()| seen.line(&mut lines, &c));
            }
            line.and_then(|()| writeln!(lines))
                .unwrap_or_else(|e| fail(format_args!("the trace: {e}")));
        }
    };
    lines.flush().ok();
    if profile {
        let hot = profile::report(jit::is_generated, main as *const () as usize, |pc| blocks.as_ref().and_then(|b| b.where_is(pc)));
        // The time in generated code by the kind of the guest's instruction it was
        // in, with how often each kind was translated and into how many of the
        // host's instructions on average (R071). "block" is a block's own
        // beginning.
        if let Some(made) = blocks.as_ref() {
            let costs = made.costs(&mem);
            let mut samples: std::collections::HashMap<Vec<u8>, u64> = std::collections::HashMap::new();
            for pc in profile::places() {
                if jit::is_generated(pc) {
                    if let Some(kind) = made.kind_at(pc, &mem) {
                        *samples.entry(kind).or_insert(0) += 1;
                    }
                }
            }
            let mut kinds: Vec<_> = costs.iter().map(|(kind, &(times, words))| (samples.get(kind).copied().unwrap_or(0), times, words, kind)).collect();
            kinds.sort_by(|a, b| b.0.cmp(&a.0).then(b.2.cmp(&a.2)).then(a.3.cmp(b.3)));
            for (met, times, words, kind) in kinds {
                let name = if kind.is_empty() { "block".to_string() } else { kind.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ") };
                eprintln!("r64m: cost: {met:>6} samples, translated {times:>7} times, {:>5.1} each: {name}", words as f64 / times.max(1) as f64);
            }
        }
        // The code of the blocks met most often, as words an assembler can be given,
        // with where each of the guest's instructions begins in them.
        for &(rip, count) in hot.iter().take(40) {
            if let Some((words, starts)) = blocks.as_ref().and_then(|b| b.code_of(rip)) {
                eprintln!("r64m: profile: block {rip:#x} {count} starts {starts:x?}");
                eprintln!("r64m: profile: words {}", words.iter().map(|w| format!("{w:08x}")).collect::<Vec<_>>().join(" "));
            }
        }
    }
    if count {
        eprintln!("r64m: {} instructions", c.steps);
    }
    // With `--jit-check`: how much of what ran was not checked, when any was not
    // (R131).
    if let (true, Some(b)) = (jit_check, blocks.as_ref()) {
        if b.stats.unchecked > 0 {
            eprintln!("r64m: --jit-check: {} blocks were run unchecked (the memory is another thread's or another process's too), {} checked", b.stats.unchecked, b.stats.checked);
        }
    }
    if let Some(why) = blocks.as_ref().and_then(|b| b.why.as_ref()) {
        let mut by_count: Vec<_> = why.iter().collect();
        by_count.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        // All of them (the first 40 until R121): the rows of the table that few
        // instructions are of are far down the list, and they are what is looked for.
        for (key, n) in by_count {
            let bytes: Vec<String> = key.iter().map(|b| format!("{b:02x}")).collect();
            eprintln!("r64m: why: {n:>12} {}", bytes.join(" "));
        }
    }
    if let Some(why) = blocks.as_ref().and_then(|b| b.why_stood.as_ref()) {
        let mut by_count: Vec<_> = why.iter().collect();
        by_count.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        for (key, n) in by_count.into_iter().take(20) {
            let bytes: Vec<String> = key.iter().map(|b| format!("{b:02x}")).collect();
            eprintln!("r64m: why, where no block begins: {n:>12} {}", bytes.join(" "));
        }
    }
    if jit::translate::COUNTING.load(std::sync::atomic::Ordering::Relaxed) {
        if let Some(made) = blocks.as_ref() {
            let (rows, begun) = jit::run::count_report(&made.counted);
            let (ran, host): (u64, u64) = rows.iter().fold((0, 0), |a, r| (a.0 + r.1, a.1 + r.2));
            eprintln!("r64m: count: {ran} instructions run in blocks ({} by r64m's own count), {host} of the host's, {:.2} each; blocks begun {begun}, {:.1} instructions each", made.stats.in_blocks, host as f64 / ran.max(1) as f64, ran as f64 / begun.max(1) as f64);
            // All of them (the first 40 until R244): two runs are told apart by
            // the rows far down the list.
            for (kind, n, h) in rows.iter() {
                let name: Vec<String> = kind.iter().map(|b| format!("{b:02x}")).collect();
                eprintln!("r64m: count: {:>5.1}% of the host's {:>12} run {:>6.2} each: {}", 100.0 * *h as f64 / host.max(1) as f64, n, *h as f64 / (*n).max(1) as f64, name.join(" "));
            }
        }
    }
    if let (true, Some(blocks)) = (jit_stats, &blocks) {
        let s = &blocks.stats;
        eprintln!(
            "r64m: jit: {} blocks, entered {} times, {} of {} instructions in blocks, {} jumps joined, {} checked, {} left by a fault, {} stores made beside code, {} pages' blocks forgotten, emptied {} times",
            s.blocks, s.entered, s.in_blocks, c.steps, s.joined, s.checked, s.faults, s.beside, s.forgotten, s.emptied
        );
        eprintln!(
            "r64m: jit: left for the interpreter {}, at a way out not yet joined {}, by an address not in the table {} (of which its place held another {}), by a fault {}",
            s.left_for_interpreter, s.left_unjoined, s.left_missed, s.missed_taken, s.faults
        );
        if jit::cache::on() {
            eprintln!("r64m: jit: {} blocks taken from the cache, {} instructions translated", s.from_cache, s.translated);
        }
        if s.refused != 0 {
            eprintln!("r64m: jit: {} instructions made again with plain accesses, the host having refused an ordered one for its alignment", s.refused);
        }
        eprintln!(
            "r64m: jit: a way out not yet joined arrived at a block {}, where no block begins {}, at an address not yet made {}; the table grew {} times",
            s.unjoined_to_block, s.unjoined_to_stood_in, s.unjoined_to_cold, s.grown
        );
        // (Timed only when this is asked for: the clock is read twice for each.)
        eprintln!(
            "r64m: jit: {:.3} s making blocks, {:.3} s in generated code",
            s.making as f64 / 1e9,
            s.running as f64 / 1e9
        );
    }
    sys::process_ends(&mut mem, &system);
    jit::cache::save();
    account(path, blocks.as_ref(), c.steps);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::{banner, shebang};

    #[test]
    fn the_program_a_script_names() {
        assert_eq!(shebang(b"#!/bin/sh\necho hi\n"), Some((b"/bin/sh".to_vec(), None)));
        // One argument, which is all the rest of the line as the kernel has it.
        assert_eq!(shebang(b"#! /usr/bin/env  python3 -u \n"), Some((b"/usr/bin/env".to_vec(), Some(b"python3 -u".to_vec()))));
        assert_eq!(shebang(b"#!/bin/busybox sh"), Some((b"/bin/busybox".to_vec(), Some(b"sh".to_vec()))));
        // Bytes as they are, UTF-8 or not (R173).
        assert_eq!(shebang(b"#!/opt/\xff/sh \xfe\n"), Some((b"/opt/\xff/sh".to_vec(), Some(b"\xfe".to_vec()))));
        assert_eq!(shebang(b"\x7fELF"), None);
        assert_eq!(shebang(b"#!\n"), None);
    }

    #[test]
    fn the_banner_names_the_version() {
        assert!(banner().starts_with("r64m 0.2.0-beta.2"));
    }
}
