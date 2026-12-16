//! Programs of an x86-64 container run by r64m, held to what the real machine printed
//! for the same programs (ADR 0017, point 5).
//!
//! The cases are data: `tests/container/*.txt`, each a list of commands with the
//! standard output and the exit code that an x86-64 Linux gave. A command after
//! "$ " is a program and its arguments; one after "$$ " is given whole to the shell; one
//! after "$c " names a C program of `tests/c`, which is compiled once by the image's GCC
//! and run (ADR 0023). A line "! waits WAY: WHY" after a case's command says that
//! the case is known not to pass by that way yet (or by any: `all`) and what it
//! waits for: it is shown as ignored, with the reason in its name, and not run. A line
//! "! strict: WHY" there says that the case is run with `--strict-memory`: what it
//! holds is what generated code does with the checks of addresses (ADR 0024). With
//! `R64M_STRICT` set every case is run so. A case is run three
//! ways (the interpreter, the JIT, the JIT with every block checked) and must give
//! that output and that code each time.
//!
//! They can be run only where the programs are: on Linux, with the x86-64 image a
//! file's cases were taken in as the root (r64m hands a program's paths to the kernel
//! as they are). Each file's first line names a file that is there in its image
//! (`#! needs PATH`); where that is not, the file's cases are shown as ignored. The image is not in the repository. To run them, the test and r64m are
//! built for arm64 Linux and started inside such a container, with `R64M_BIN` saying
//! where r64m is there (the place Cargo knows is the building host's).

use libtest_mimic::{Arguments, Failed, Trial};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The three ways each case is run.
const WAYS: [(&str, &[&str]); 3] = [("interpreter", &["--interpret"]), ("jit", &[]), ("jit_check", &["--jit-check"])];

/// The C programs a case may name (ADR 0023): each a file of `tests/c`, held here
/// because the test runs in a container, where the repository is not. A file that
/// is not in this list is not run.
const C: [(&str, &str); 63] = [
    ("shared_mutex", include_str!("c/shared_mutex.c")),
    ("shared_cond", include_str!("c/shared_cond.c")),
    ("shared_sem", include_str!("c/shared_sem.c")),
    ("sysv", include_str!("c/sysv.c")),
    ("sysv_sem", include_str!("c/sysv_sem.c")),
    ("sysv_msg", include_str!("c/sysv_msg.c")),
    ("robust", include_str!("c/robust.c")),
    ("robust_killed", include_str!("c/robust_killed.c")),
    ("sched", include_str!("c/sched.c")),
    ("memlock", include_str!("c/memlock.c")),
    ("files", include_str!("c/files.c")),
    ("watch", include_str!("c/watch.c")),
    ("identity", include_str!("c/identity.c")),
    ("process", include_str!("c/process.c")),
    ("timers", include_str!("c/timers.c")),
    ("mqueue", include_str!("c/mqueue.c")),
    ("refused", include_str!("c/refused.c")),
    ("not_there", include_str!("c/not_there.c")),
    ("aio", include_str!("c/aio.c")),
    ("left", include_str!("c/left.c")),
    ("seccomp", include_str!("c/seccomp.c")),
    ("ptrace", include_str!("c/ptrace.c")),
    ("posix_shm", include_str!("c/posix_shm.c")),
    ("shared_file", include_str!("c/shared_file.c")),
    ("threads_share", include_str!("c/threads_share.c")),
    ("locked_unaligned", include_str!("c/locked_unaligned.c")),
    ("memory_order", include_str!("c/memory_order.c")),
    ("memory_order_strings", concat!("#define STRINGS 1\n", include_str!("c/memory_order.c"))),
    ("memory_order_across", concat!("#define ACROSS 1\n", include_str!("c/memory_order.c"))),
    ("faults", include_str!("c/faults.c")),
    ("flags_at_a_fault", include_str!("c/flags_at_a_fault.c")),
    ("far_addresses", include_str!("c/far_addresses.c")),
    ("mremap", include_str!("c/mremap.c")),
    ("fork_advice", include_str!("c/fork_advice.c")),
    ("prctl_commands", include_str!("c/prctl_commands.c")),
    ("fcntl_commands", include_str!("c/fcntl_commands.c")),
    ("ioctl_commands", include_str!("c/ioctl_commands.c")),
    ("socket_options", include_str!("c/socket_options.c")),
    ("signal_delivery", include_str!("c/signal_delivery.c")),
    ("signal_context", include_str!("c/signal_context.c")),
    ("proc_self", include_str!("c/proc_self.c")),
    ("futex_ops", include_str!("c/futex_ops.c")),
    ("socket_messages", include_str!("c/socket_messages.c")),
    ("limits", include_str!("c/limits.c")),
    ("waiting", include_str!("c/waiting.c")),
    ("clone_vm", include_str!("c/clone_vm.c")),
    ("clone_sharing", include_str!("c/clone_sharing.c")),
    ("event_waits", include_str!("c/event_waits.c")),
    ("float_environment", include_str!("c/float_environment.c")),
    ("x87_exceptions", include_str!("c/x87_exceptions.c")),
    ("thread_signals", include_str!("c/thread_signals.c")),
    ("time_calls", include_str!("c/time_calls.c")),
    ("vdso", include_str!("c/vdso.c")),
    ("fexecve", include_str!("c/fexecve.c")),
    ("descriptors", include_str!("c/descriptors.c")),
    ("debugging", include_str!("c/debugging.c")),
    ("attaching", include_str!("c/attaching.c")),
    ("seizing", include_str!("c/seizing.c")),
    ("sleeping", include_str!("c/sleeping.c")),
    ("maps", include_str!("c/maps.c")),
    ("file_end", include_str!("c/file_end.c")),
    ("stack", include_str!("c/stack.c")),
    ("code_pages", include_str!("c/code_pages.c")),
    ("fork_memory", include_str!("c/fork_memory.c")),
];

/// Where a case's C program is written and compiled.
const C_DIR: &str = "/tmp/r64m-c";

/// One case: a program with its arguments, what it prints, and how it ends.
struct Case {
    /// A file to be there before the command runs: its name and its text.
    file: Option<(String, &'static str)>,
    /// The ways it is known not to pass by yet (`all` for every way), each with
    /// what it waits for.
    waits: Vec<(String, String)>,
    /// Run with `--strict-memory` (ADR 0024).
    strict: bool,
    command: Vec<String>,
    output: Vec<u8>,
    code: i32,
}

/// The cases of one file. A line that begins with `#` before the first case is a
/// comment. An argument is as it stands in the file: `\n` there is the two
/// characters, as a shell would hand them on.
fn cases(text: &str) -> Vec<Case> {
    let mut all = Vec::new();
    let mut now: Option<Case> = None;
    for line in text.lines() {
        if let Some(script) = line.strip_prefix("$$ ") {
            assert!(now.is_none(), "a case without its end before: {line}");
            now = Some(Case { file: None, waits: Vec::new(), strict: false, command: vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()], output: Vec::new(), code: 0 });
        } else if let Some(name) = line.strip_prefix("$c ") {
            assert!(now.is_none(), "a case without its end before: {line}");
            let text = C.iter().find(|(n, _)| *n == name).unwrap_or_else(|| panic!("no C program named {name} in the list")).1;
            // Compiled once, by the image's GCC run by r64m's JIT (`compiled`), and
            // then run by the way the case is (R141: compiling it by each way was
            // most of the suites' time, and holds GCC, which the cases of `gcc`
            // hold already).
            let script = format!("cd {C_DIR} && ./{name}");
            now = Some(Case { file: Some((format!("{C_DIR}/{name}.c"), text)), waits: Vec::new(), strict: false, command: vec!["/bin/sh".to_string(), "-c".to_string(), script], output: Vec::new(), code: 0 });
        } else if let Some(command) = line.strip_prefix("$ ") {
            assert!(now.is_none(), "a case without its end before: {line}");
            now = Some(Case { file: None, waits: Vec::new(), strict: false, command: command.split(' ').map(String::from).collect(), output: Vec::new(), code: 0 });
        } else if let (Some(waits), Some(case)) = (line.strip_prefix("! waits "), now.as_mut().filter(|c| c.output.is_empty())) {
            let (way, why) = waits.split_once(": ").expect("`! waits WAY: WHY`");
            case.waits.push((way.to_string(), why.to_string()));
        } else if let (Some(_), Some(case)) = (line.strip_prefix("! strict: "), now.as_mut().filter(|c| c.output.is_empty())) {
            case.strict = true;
        } else if let (Some(code), true) = (line.strip_prefix("? "), now.is_some()) {
            let mut case = now.take().unwrap();
            case.code = code.parse().expect("an exit code");
            all.push(case);
        } else if let Some(case) = &mut now {
            case.output.extend(line.as_bytes());
            case.output.push(b'\n');
        } else {
            assert!(line.is_empty() || line.starts_with('#'), "neither a comment nor a case: {line}");
        }
    }
    assert!(now.is_none(), "the last case has no end");
    all
}

fn r64m() -> PathBuf {
    match std::env::var_os("R64M_BIN") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env!("CARGO_BIN_EXE_r64m")),
    }
}

/// The cases that make files make them by fixed names: one of those at a time.
static FILES: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// How long a case may take by the JIT, and by the two ways that take many times as
/// long, before it is taken for one that will not end (R060: a case stood for 41
/// minutes on the CI and the job with it; nothing said where).; `R64M_CASE_SECONDS` says
/// another limit).
fn most(way: &[&str]) -> std::time::Duration {
    let asked = std::env::var("R64M_CASE_SECONDS").ok().and_then(|s| s.parse().ok());
    std::time::Duration::from_secs(asked.unwrap_or(if way.is_empty() { 300 } else { 1800 }))
}

/// Every process there is (the container's: the cases run in one) and every thread
/// of each: its state and the call it is in, with the call's arguments, as the
/// kernel says them. What a case that does not end is waiting for.
fn who_waits() -> String {
    let mut said = String::new();
    let mut processes: Vec<u32> = std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
    processes.sort();
    for process in processes {
        let read = |file: &str| std::fs::read_to_string(format!("/proc/{process}/{file}")).unwrap_or_default();
        said += &format!("  process {process}: {}\n", read("cmdline").replace('\0', " ").chars().take(120).collect::<String>());
        let mut threads: Vec<u32> = std::fs::read_dir(format!("/proc/{process}/task")).into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
        threads.sort();
        for thread in threads {
            let state = read(&format!("task/{thread}/stat")).rsplit(')').next().and_then(|rest| rest.split_whitespace().next().map(str::to_string)).unwrap_or_default();
            said += &format!("    thread {thread} {state} {}\n", read(&format!("task/{thread}/syscall")).trim_end());
        }
    }
    said
}

/// The C programs compiled in this run: each by its file, with what came of it.
static COMPILED: std::sync::Mutex<Vec<(String, Result<(), String>)>> = std::sync::Mutex::new(Vec::new());

/// A case's C program written where it runs and compiled, once in a run: by the
/// image's GCC, run by r64m as nothing is said (its JIT).
fn compiled(path: &str, text: &str) -> Result<(), Failed> {
    let mut all = COMPILED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, done)) = all.iter().find(|(p, _)| p == path) {
        return done.clone().map_err(Failed::from);
    }
    let name = path.strip_prefix(&format!("{C_DIR}/")).and_then(|n| n.strip_suffix(".c")).unwrap_or(path);
    let done = std::fs::create_dir_all(C_DIR).and_then(|()| std::fs::write(path, text)).map_err(|e| format!("{path}: {e}")).and_then(|()| {
        let out = Command::new(r64m())
            .args(["/bin/sh", "-c", &format!("cd {C_DIR} && gcc -O2 -pthread {name}.c -o {name}")])
            .output()
            .map_err(|e| format!("r64m: {e}"))?;
        if out.status.success() { Ok(()) } else { Err(format!("{name}.c did not compile: {}", String::from_utf8_lossy(&out.stderr).trim_end())) }
    });
    all.push((path.to_string(), done.clone()));
    done.map_err(Failed::from)
}

fn run(case: &Case, way: &[&str]) -> Result<(), Failed> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let _one = case.command.iter().any(|a| a.contains("/tmp")).then(|| FILES.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some((path, text)) = &case.file {
        compiled(path, text)?;
    }
    // In a group of its own, so that all it started can be ended with it.
    let strict = case.strict || std::env::var_os("R64M_STRICT").is_some();
    let mut child = Command::new(r64m()).args(way).args(strict.then_some("--strict-memory")).args(&case.command).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).spawn().map_err(|e| format!("r64m: {e}"))?;
    let (mut out, mut err) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let reads_out = std::thread::spawn(move || {
        let mut all = Vec::new();
        let _ = out.read_to_end(&mut all);
        all
    });
    let reads_err = std::thread::spawn(move || {
        let mut all = Vec::new();
        let _ = err.read_to_end(&mut all);
        all
    });
    let begun = std::time::Instant::now();
    let status = loop {
        match child.try_wait().map_err(|e| format!("r64m: {e}"))? {
            Some(status) => break status,
            None if begun.elapsed() > most(way) => {
                let waits = who_waits();
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.wait();
                return Err(format!("{}\n  did not end in {} seconds. Every process and thread then, with the call each was in:\n{waits}", case.command.join(" "), most(way).as_secs()).into());
            }
            None => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    };
    // Whatever the case started that is still there is ended with it: a process
    // left behind holds the pipes open, and the reading of them below would wait
    // for it for ever (R130: a child waiting for a parent that had stopped kept the
    // whole run standing for four hours).
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let (stdout, stderr) = (reads_out.join().unwrap_or_default(), reads_err.join().unwrap_or_default());
    if stdout == case.output && status.code() == Some(case.code) {
        return Ok(());
    }
    Err(format!(
        "{}\n  the real machine: {:?}, ended with {}\n  r64m:             {:?}, {}\n  and said: {}",
        case.command.join(" "),
        String::from_utf8_lossy(&case.output),
        case.code,
        String::from_utf8_lossy(&stdout),
        status,
        String::from_utf8_lossy(&stderr).trim_end()
    )
    .into())
}

fn main() {
    let args = Arguments::from_args();
    let mut trials = Vec::new();
    let files = [
        ("busybox", include_str!("container/busybox.txt")),
        ("shell", include_str!("container/shell.txt")),
        ("gcc", include_str!("container/gcc.txt")),
        ("threads", include_str!("container/threads.txt")),
        ("shared", include_str!("container/shared.txt")),
        ("calls", include_str!("container/calls.txt")),
        ("memory", include_str!("container/memory.txt")),
        ("python", include_str!("container/python.txt")),
        ("redis", include_str!("container/redis.txt")),
        ("goal", include_str!("container/goal.txt")),
        ("nginx", include_str!("container/nginx.txt")),
        ("memcached", include_str!("container/memcached.txt")),
        ("node", include_str!("container/node.txt")),
        ("java", include_str!("container/java.txt")),
        ("go", include_str!("container/go.txt")),
        ("postgres", include_str!("container/postgres.txt")),
        ("perl", include_str!("container/perl.txt")),
        ("httpd", include_str!("container/httpd.txt")),
        ("haproxy", include_str!("container/haproxy.txt")),
        ("ruby", include_str!("container/ruby.txt")),
        ("php", include_str!("container/php.txt")),
        ("rabbitmq", include_str!("container/rabbitmq.txt")),
        ("debugger", include_str!("container/debugger.txt")),
    ];
    for (file, text) in files {
        // Only where the file's programs are.
        let needs = text.lines().next().and_then(|l| l.strip_prefix("#! needs ")).expect("a file of cases begins by saying what it needs");
        let here = cfg!(target_os = "linux") && Path::new(needs).exists();
        for case in cases(text) {
            let case = std::sync::Arc::new(case);
            for (way, options) in WAYS {
                // Only some of the ways, where asked (`R64M_WAYS=jit`, or several
                // with commas): the interpreter and the checker take many times
                // as long, and a push is not held up for them (`cargo xtask`).
                if std::env::var("R64M_WAYS").is_ok_and(|ways| ways != "all" && !ways.split(',').any(|w| w == way)) {
                    continue;
                }
                let said: String = case.command[1..].join("_").chars().take(48).map(|c| if c.is_alphanumeric() || "-.".contains(c) { c } else { '_' }).collect();
                let waits = case.waits.iter().find(|(w, _)| w == way || w == "all");
                let name = match waits {
                    Some((_, why)) => format!("{file}::{said}::{way} (waits for {why})"),
                    None => format!("{file}::{said}::{way}"),
                };
                let case = case.clone();
                trials.push(Trial::test(name, move || run(&case, options)).with_ignored_flag(!here || waits.is_some()));
            }
        }
    }
    libtest_mimic::run(&args, trials).exit();
}
