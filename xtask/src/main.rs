//! r64m's tools (ADR 0012: Rust here too), started as `cargo xtask COMMAND`:
//!
//!   cargo xtask test [ARGUMENTS]       the unit tests, the primitives and the traces
//!   cargo xtask guest                  the guest's own programs, built and run
//!   cargo xtask images build [DIR]     the images that are built here
//!   cargo xtask images load DIR        the same, taken from files `build DIR` left
//!   cargo xtask container [--ways W] [--jobs N] [SUITE ...]
//!                                      programs of x86-64 images, held to the real machine
//!   cargo xtask suites [--hal [--take]] [SUITE ...]
//!                                      real software's own test suites (tools/suites),
//!                                      fetched by hash, built and run under r64m and
//!                                      held to hal's answers; or run on hal three times
//!                                      (xtask/src/suites.rs)
//!   cargo xtask ci [--ways W]          all of the above that this host can run
//!   cargo xtask install                r64m made Docker's runner of x86-64 images here
//!   cargo xtask uninstall              and taken away again
//!   cargo xtask status                 whether it is, and what else is registered
//!   cargo xtask waits                  every process and thread here, and the call each is in
//!   cargo xtask bench [--this FILE] [--against FILE,qemu,native] [--rounds N] [--cache] [--cold N] [WORK ...]
//!                                      the measure: GCC compiling, NetHack built, Python
//!                                      started, each a number of times, by this tree's r64m
//!                                      and, in turn with it, another's
//!   cargo xtask oracle HOST [--write DIR] [NAME ...]
//!                                      the traces of g64m's cases taken on an x86-64
//!                                      Linux host (an ssh name) by `xtask step`, which
//!                                      is the real CPU stepped, and compared with those
//!                                      kept (xtask/src/oracle.rs)
//!   cargo xtask vectors HOST [--cpu=haswell] [NAME ...]
//!                                      a case for each row of the instruction table,
//!                                      its trace taken on HOST and kept in
//!                                      tests/vectors (the test `vectors` holds r64m
//!                                      to them)
//!
//! The same commands are what the CI runs (.github/workflows/ci.yml): what passes
//! here passes there.
//!
//! Where things run. On macOS `test` is the host's `cargo test`. On Linux everything
//! is built for arm64 Linux with musl, as r64m itself is for a container: the
//! container tests start r64m inside an x86-64 image, where there is no C library
//! of the host's to link to. The primitives and the traces need g64m's checkout
//! (beside this one, or where `R64M_G64M` says) and, for the traces, `nasm`.

mod oracle;
mod suites;

use std::path::{Path, PathBuf};
use std::process::{Command, exit};

/// What r64m is built for to run in a container, and what the guest's programs are.
const LINUX: &str = "aarch64-unknown-linux-musl";
const GUEST: &str = "x86_64-unknown-linux-musl";

/// Where a suite's image comes from.
enum Image {
    /// Docker Hub's, by its digest: the very image the cases were taken in on hal.
    Hub(&'static str),
    /// Built from `tools/images/NAME/Dockerfile` and tagged `r64m-test-NAME:amd64`.
    Built(&'static str),
}

/// The files of cases (`tests/container/*.txt`) and the image each was taken in.
/// A file is chosen by its name as a filter of the tests' names.
const SUITES: [(&str, Image, &[&str]); 18] = [
    ("gcc", Image::Built("gcc"), &["busybox::", "shell::", "gcc::", "threads::", "shared::", "calls::", "memory::"]),
    // The same programs of threads and fork with the GNU C library (R065).
    ("glibc", Image::Built("glibc"), &["threads::", "shared::", "calls::", "memory::"]),
    // A real gdb and strace (R186), in an image of their own: Python's suite runs
    // gdb's tests where there is a gdb.
    ("debug", Image::Built("debug"), &["debugger::"]),
    ("python", Image::Hub("python@sha256:e48f59cdba69a3cbd9ed2cf0f348d90d45a8d350d98134cf1070bc106ee9ed90"), &["python::"]),
    ("redis", Image::Hub("redis@sha256:7958cfbb9d152f87dadfbc89f1b0b15938f0b81ff8982feb327476f4911935c3"), &["redis::"]),
    ("goal", Image::Built("goal"), &["goal::"]),
    // nginx:alpine, memcached:alpine, node:22-alpine, eclipse-temurin:21-jre-alpine,
    // golang:1.23-alpine and postgres:17-alpine as they were on 2026-11-26 (R047).
    ("nginx", Image::Hub("nginx@sha256:54845972134f849c623fe5cfbedee7e1d35a5708c84a4f36bf9471a9b7aa673d"), &["nginx::"]),
    ("memcached", Image::Hub("memcached@sha256:4c212724c5f8a4db867cf61626dff2d4447a0474d5a103093fe61d663e535f64"), &["memcached::"]),
    ("node", Image::Hub("node@sha256:12f54cafa58d0e96554ae05871e29663ff7241836377dc9a7916449b8adb062c"), &["node::"]),
    ("java", Image::Hub("eclipse-temurin@sha256:c788d7d9ddc1cf0cf38a1735e14792eb2ff4dc6886e9658771095b7e36a69523"), &["java::"]),
    ("go", Image::Hub("golang@sha256:a7ecaac5efda22510d8c903bdc6b19026543f1eac3317d47363680df22161bd8"), &["go::"]),
    ("postgres", Image::Hub("postgres@sha256:e80acae3f1109e8e4533618b594918936f2858c63afc7204c4773148a673add8"), &["postgres::"]),
    // More images, as they were on 2026-11-29 (R094): perl:5.40-slim, httpd:2.4,
    // haproxy:3.1.
    ("perl", Image::Hub("perl@sha256:6de6c5ca04dd4a5abcc444eca75a7ad2ecfdf751b0fbb0e15282db85f41cfddc"), &["perl::"]),
    ("httpd", Image::Hub("httpd@sha256:eef26a140e2817b6d9fa9b9eba883eb79b5a40032ca988503c8f7e40f90d0959"), &["httpd::"]),
    ("haproxy", Image::Hub("haproxy@sha256:e17b7c578bdec8f289d5549b64de15b2f335c67f5dc687c949b59acac4edb9e4"), &["haproxy::"]),
    ("ruby", Image::Hub("ruby@sha256:d1495ff8630c2f86d61f9bda1b8951851f90274aa840c7e62e97876f7c4b3130"), &["ruby::"]),
    ("php", Image::Hub("php@sha256:150f2510d8d74a01a9dffa2fcaf1ec59050b9b8d6cf5c29ffa32b668f4fa0f01"), &["php::"]),
    ("rabbitmq", Image::Hub("rabbitmq@sha256:aa82e78ca0dfa59f4eeb9e8086ac7b5c8e0b31a7bb978d948c6d32756802fb27"), &["rabbitmq::"]),
];

/// The repository: where xtask was built from, or where `R64M_ROOT` says (xtask built
/// for arm64 Linux and copied to a host that has no Rust, to measure there: R082).
fn root() -> PathBuf {
    match std::env::var_os("R64M_ROOT") {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("xtask is a folder of the repository").to_path_buf(),
    }
}

fn fail(what: impl std::fmt::Display) -> ! {
    eprintln!("xtask: {what}");
    exit(1)
}

/// `cargo` in the repository, with the linker a build for another target needs.
fn cargo() -> Command {
    let mut c = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    c.current_dir(root());
    for target in ["AARCH64_UNKNOWN_LINUX_MUSL", "X86_64_UNKNOWN_LINUX_MUSL"] {
        let name = format!("CARGO_TARGET_{target}_LINKER");
        if std::env::var_os(&name).is_none() {
            c.env(name, "rust-lld");
        }
    }
    c
}

/// Says the command and runs it; whether it ended well.
fn ran(c: &mut Command) -> bool {
    eprintln!("xtask: {c:?}");
    c.status().unwrap_or_else(|e| fail(format_args!("{c:?}: {e}"))).success()
}

fn must(c: &mut Command) {
    if !ran(c) {
        fail(format_args!("failed: {c:?}"));
    }
}

/// The arguments that make a build one for arm64 Linux, where the host is Linux.
fn for_linux() -> &'static [&'static str] {
    if cfg!(target_os = "linux") { &["--target", LINUX] } else { &[] }
}

/// The unit tests, the primitives and the traces: not the container cases, which
/// run where a file of the image they name is, and on a Linux host with a shell
/// and a compiler of its own would take the host's programs for the image's (the
/// CI's first run did), nor the guest's, which `guest` builds first.
fn test(more: &[String]) -> bool {
    let limit = std::env::var("R64M_TEST_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(420);
    ran_within(cargo().args(["test", "--release", "--bin", "r64m", "--test", "prim", "--test", "trace", "--test", "vectors"]).args(for_linux()).args(more), limit)
}

/// Runs the command, in a group of its own, for `limit` seconds at most. Past them
/// it has not ended and is taken for one that will not (R058: two unit tests stood
/// on the CI for 24 minutes and nothing said where): every process of this user's
/// that the kernel shows is said with its threads, each by its name (the test
/// harness names a thread by its test), its state and the call it is in; then the
/// group is ended. `R64M_TEST_SECONDS` says another limit. (The kernel keeps 15
/// letters of a thread's name: the module of its test, not which test. Which tests
/// had not ended the harness has said itself by then, each after its first minute.)
fn ran_within(c: &mut Command, limit: u64) -> bool {
    use std::os::unix::process::CommandExt;
    eprintln!("xtask: {c:?} ({limit} seconds at most)");
    let mut child = c.process_group(0).spawn().unwrap_or_else(|e| fail(format_args!("{c:?}: {e}")));
    let begun = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if begun.elapsed().as_secs() > limit => break,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(e) => fail(format_args!("{c:?}: {e}")),
        }
    }
    eprintln!("xtask: not ended in {limit} seconds. Every process and thread then, with the call each was in:");
    eprint!("{}", who_waits());
    // The group: the leader's id, negated, to `kill`, which is in every system's
    // own tools (this crate has no dependencies to make the call with).
    let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", child.id())]).status();
    let _ = child.wait();
    false
}

/// Every process the kernel lets this one read (`/proc`; nothing where there is
/// none, as on macOS) and every thread of each: its name, its state, and the call it
/// is in with the call's arguments.
fn who_waits() -> String {
    let numbers = |dir: String| -> Vec<u32> {
        let mut all: Vec<u32> = std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect();
        all.sort();
        all
    };
    let mut said = String::new();
    for process in numbers("/proc".to_string()) {
        let read = |file: &str| std::fs::read_to_string(format!("/proc/{process}/{file}")).unwrap_or_default();
        // Only what can be read to the end: this user's own processes.
        let call = read(&format!("task/{process}/syscall"));
        if call.is_empty() {
            continue;
        }
        said += &format!("  process {process}: {}\n", read("cmdline").replace('\0', " ").chars().take(140).collect::<String>());
        for thread in numbers(format!("/proc/{process}/task")) {
            let state = read(&format!("task/{thread}/stat")).rsplit(')').next().and_then(|rest| rest.split_whitespace().next().map(str::to_string)).unwrap_or_default();
            said += &format!("    thread {thread} {:<16} {state} {}\n", read(&format!("task/{thread}/comm")).trim_end(), read(&format!("task/{thread}/syscall")).trim_end());
        }
    }
    if said.is_empty() {
        said = "  (nothing to read here: no /proc)\n".to_string();
    }
    said
}

/// The guest's programs built for x86-64 Linux, and the tests that run them. Only
/// Linux can run them; elsewhere the tests show every case as ignored.
fn guest() -> bool {
    must(cargo().args(["build", "--release", "--manifest-path", "guest/Cargo.toml", "--target", GUEST]));
    ran(cargo().args(["test", "--release", "--test", "guest"]).args(for_linux()))
}

fn tag(name: &str) -> String {
    format!("r64m-test-{name}:amd64")
}

fn built() -> impl Iterator<Item = &'static str> {
    SUITES.iter().filter_map(|(_, image, _)| match image {
        Image::Built(name) => Some(*name),
        Image::Hub(_) => None,
    })
}

/// `build`: the images that are made here, and with a folder each one saved there
/// as a file. `load`: taken from such files. (The CI builds them on an x86-64
/// machine, where their own programs run to build them, and runs them on arm64.)
fn images(args: &[String]) {
    let dir = args.get(1).map(|d| root().join(d));
    match args.first().map(String::as_str) {
        Some("build") => {
            for name in built() {
                must(Command::new("docker").args(["build", "--platform", "linux/amd64", "-t", &tag(name)]).arg(root().join("tools/images").join(name)));
                if let Some(dir) = &dir {
                    std::fs::create_dir_all(dir).unwrap_or_else(|e| fail(format_args!("{}: {e}", dir.display())));
                    must(Command::new("docker").args(["save", "-o"]).arg(dir.join(format!("{name}.tar"))).arg(tag(name)));
                }
            }
        }
        Some("load") => {
            let dir = dir.unwrap_or_else(|| fail("images load DIR"));
            for name in built() {
                must(Command::new("docker").args(["load", "-i"]).arg(dir.join(format!("{name}.tar"))));
            }
        }
        _ => fail("images build [DIR] | images load DIR"),
    }
}

/// The value of an option given as `--name VALUE`, taken out of the arguments.
fn option(args: &mut Vec<String>, name: &str) -> Option<String> {
    let at = args.iter().position(|a| a == name)?;
    if at + 1 >= args.len() {
        fail(format_args!("{name} needs a value"));
    }
    args.remove(at);
    Some(args.remove(at))
}

/// r64m and the container tests built for arm64 Linux and put in one folder, which
/// a container is given as `/r`.
fn stage() -> PathBuf {
    must(cargo().args(["build", "--release", "--target", LINUX]));
    let mut c = cargo();
    c.args(["test", "--release", "--target", LINUX, "--no-run", "--test", "container", "--message-format=json"]);
    eprintln!("xtask: {c:?}");
    let out = c.stderr(std::process::Stdio::inherit()).output().unwrap_or_else(|e| fail(format_args!("cargo: {e}")));
    if !out.status.success() {
        fail("the container tests were not built");
    }
    // The line of Cargo's that names the test's file: `"executable":"PATH"` in the
    // message about the target named `container`.
    let text = String::from_utf8_lossy(&out.stdout);
    let test = text
        .lines()
        .filter(|l| l.contains("\"name\":\"container\""))
        .find_map(|l| l.split("\"executable\":\"").nth(1)?.split('"').next().map(PathBuf::from))
        .unwrap_or_else(|| fail("Cargo did not say where the container tests were built"));
    let dir = root().join("target/stage");
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| fail(format_args!("{}: {e}", dir.display())));
    for (from, to) in [(root().join("target").join(LINUX).join("release/r64m"), "r64m"), (test, "container")] {
        std::fs::copy(&from, dir.join(to)).unwrap_or_else(|e| fail(format_args!("{}: {e}", from.display())));
    }
    dir
}

/// One file of cases in its image; whether every case passed, and what was said.
fn suite(stage: &Path, image: &str, filter: &str, ways: &str) -> (bool, String) {
    let mut c = Command::new("docker");
    c.args(["run", "--rm", "--platform", "linux/amd64", "-e", "R64M_BIN=/r/r64m", "-e"]);
    c.arg(format!("R64M_WAYS={ways}"));
    // How long a case may take, where the one who runs the suites says another
    // limit than the test's own (`R64M_CASE_SECONDS`, as the test reads it).
    if let Ok(seconds) = std::env::var("R64M_CASE_SECONDS") {
        c.args(["-e", &format!("R64M_CASE_SECONDS={seconds}")]);
    }
    // Every case with `--strict-memory`, where asked (ADR 0024, point 6).
    if std::env::var_os("R64M_STRICT").is_some() {
        c.args(["-e", "R64M_STRICT=1"]);
    }
    // Every case as another CPU, where asked (`R64M_CPU`, which r64m reads: R239).
    if let Ok(cpu) = std::env::var("R64M_CPU") {
        c.args(["-e", &format!("R64M_CPU={cpu}")]);
    }
    c.arg("-v").arg(format!("{}:/r:ro", stage.display()));
    c.args(["--entrypoint", "/r/container", image, filter]);
    let said = format!("xtask: {c:?}\n");
    let out = c.output().unwrap_or_else(|e| fail(format_args!("docker: {e}")));
    let text = said + &String::from_utf8_lossy(&out.stdout) + &String::from_utf8_lossy(&out.stderr);
    // A file whose cases were all passed over (its image is not what it needs)
    // passes nothing: that is not a pass.
    let some = text.lines().any(|l| l.starts_with("test result: ok.") && !l.contains(" 0 passed"));
    (out.status.success() && some, text)
}

fn container(mut args: Vec<String>) -> bool {
    let ways = option(&mut args, "--ways").unwrap_or_else(|| "all".to_string());
    let jobs: usize = option(&mut args, "--jobs").map_or(1, |n| n.parse().unwrap_or_else(|_| fail("--jobs N")));
    if let Some(unknown) = args.iter().find(|a| !SUITES.iter().any(|(name, ..)| name == a)) {
        let names: Vec<&str> = SUITES.iter().map(|s| s.0).collect();
        fail(format_args!("no suite named {unknown}: there are {}", names.join(", ")));
    }
    let stage = stage();
    let mut work = Vec::new();
    for (name, image, filters) in &SUITES {
        if !args.is_empty() && !args.iter().any(|a| a == name) {
            continue;
        }
        let image = match image {
            Image::Hub(image) => image.to_string(),
            Image::Built(dir) => {
                let image = tag(dir);
                if !Command::new("docker").args(["image", "inspect", &image]).output().is_ok_and(|o| o.status.success()) {
                    fail(format_args!("no image {image}: `cargo xtask images build` makes it"));
                }
                image
            }
        };
        work.extend(filters.iter().map(|filter| (image.clone(), *filter)));
    }
    let work = std::sync::Mutex::new(work.into_iter());
    let failed = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..jobs.max(1) {
            s.spawn(|| {
                loop {
                    let Some((image, filter)) = work.lock().unwrap().next() else { break };
                    let (ok, text) = suite(&stage, &image, filter, &ways);
                    // Whole, so that two suites' lines are not mixed.
                    print!("{text}");
                    if !ok {
                        failed.lock().unwrap().push(filter);
                    }
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    if !failed.is_empty() {
        eprintln!("xtask: failed: {}", failed.join(" "));
    }
    failed.is_empty()
}

// ---- Docker's runner of x86-64 images ---------------------------------------------
//
// The kernel that runs the containers (the VM's, with Docker on a Mac) starts a
// program it cannot run itself by what is registered with `binfmt_misc`. `install`
// registers r64m there for x86-64 programs (R049); an entry made later is asked
// first, so QEMU's or Rosetta's, if there is one, is left as it is and comes back
// to work when r64m's is removed. The list can only be written from inside that
// kernel's world with every right: by a container started `--privileged`. The
// container's image is made here of two files and nothing else: r64m, and this
// program built for arm64 Linux, which does the writing.

/// The image of the two files, and the entry's name in the kernel's list.
const HELPER: &str = "r64m-install";
const ENTRY: &str = "r64m";
const BINFMT: &str = "/proc/sys/fs/binfmt_misc";

/// The line that registers r64m: programs that begin as a 64-bit little-endian ELF
/// file for x86-64, a program or a shared object (the mask passes over the
/// system's own byte and the low bit of the type). Flag P: r64m is given the
/// program's path and then the first argument the program was started with (it
/// knows this order by its name, `r64m-binfmt`). Flag F: the kernel opens r64m's
/// file now and holds it, so every container finds it whatever its own files are.
const RULE: &str = r":r64m:M::\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\x3e\x00:\xff\xff\xff\xff\xff\xfe\xfe\x00\xff\xff\xff\xff\xff\xff\xff\xff\xfe\xff\xff\xff:/r64m-binfmt:PF";

/// Builds r64m and this program for arm64 Linux and makes the image of them.
fn helper() {
    must(cargo().args(["build", "--release", "--target", LINUX]));
    must(cargo().args(["build", "--release", "--manifest-path", "xtask/Cargo.toml", "--target", LINUX]));
    let dir = root().join("target/install");
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| fail(format_args!("{}: {e}", dir.display())));
    for (from, to) in [(root().join("target").join(LINUX).join("release/r64m"), "r64m-binfmt"), (root().join("xtask/target").join(LINUX).join("release/xtask"), "xtask")] {
        std::fs::copy(&from, dir.join(to)).unwrap_or_else(|e| fail(format_args!("{}: {e}", from.display())));
    }
    std::fs::write(dir.join("Dockerfile"), "FROM scratch\nCOPY r64m-binfmt xtask /\nENTRYPOINT [\"/xtask\"]\n").unwrap_or_else(|e| fail(format_args!("{}: {e}", dir.display())));
    must(Command::new("docker").args(["build", "--quiet", "--platform", "linux/arm64", "--tag", HELPER]).arg(&dir));
}

/// Runs this program in the image, with every right, for one of the three commands.
fn in_the_kernels_world(command: &str) -> bool {
    helper();
    ran(Command::new("docker").args(["run", "--rm", "--privileged", "--platform", "linux/arm64", HELPER, command]))
}

/// The kernel's list, mounted if this container does not see it yet.
fn list() -> PathBuf {
    let dir = PathBuf::from(BINFMT);
    if !dir.join("register").exists() && !(mount_the_list() && dir.join("register").exists()) {
        fail(format_args!("{BINFMT} is not to be had: this must run in a container started with --privileged, on a kernel with binfmt_misc"));
    }
    dir
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn mount_the_list() -> bool {
    // mount("binfmt_misc", BINFMT, "binfmt_misc", 0, null): the kernel's call 40, made
    // by hand: this crate has no dependencies.
    let (source, kind) = (c"binfmt_misc", c"binfmt_misc");
    let target = std::ffi::CString::new(BINFMT).expect("no zero in it");
    let answer: i64;
    unsafe {
        std::arch::asm!("svc 0", in("x8") 40u64, inlateout("x0") source.as_ptr() as i64 => answer, in("x1") target.as_ptr(), in("x2") kind.as_ptr(), in("x3") 0u64, in("x4") 0u64, options(nostack));
    }
    answer == 0
}

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
fn mount_the_list() -> bool {
    false
}

fn write_to(file: &Path, what: &str) {
    use std::io::Write;
    let done = std::fs::OpenOptions::new().write(true).open(file).and_then(|mut f| f.write_all(what.as_bytes()));
    done.unwrap_or_else(|e| fail(format_args!("{}: {e}", file.display())));
}

/// What the kernel says of r64m's entry and which others there are.
fn say_the_list(dir: &Path) {
    match std::fs::read_to_string(dir.join(ENTRY)) {
        Ok(entry) => println!("r64m is registered:\n{}", entry.trim_end()),
        Err(_) => println!("r64m is not registered"),
    }
    let mut others: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != ENTRY && n != "register" && n != "status").collect();
    others.sort();
    println!("the other entries: {}", if others.is_empty() { "none".to_string() } else { others.join(", ") });
}

/// The three commands as the container runs them.
fn in_the_container(command: &str) {
    let dir = list();
    let entry = dir.join(ENTRY);
    if matches!(command, "registers" | "unregisters") && entry.exists() {
        write_to(&entry, "-1");
    }
    if command == "registers" {
        write_to(&dir.join("register"), RULE);
    }
    say_the_list(&dir);
}

// ---- The measure (R081) -----------------------------------------------------------------
//
// What is timed, where, and how often. Each is run by r64m in its own x86-64 image, the
// clock read by a program of the host's own inside the container (this one, built for
// arm64 Linux), so that neither Docker's starting a container nor a shell of the
// guest's is in the time. With `--against` another r64m runs each round in turn with
// this tree's: the two meet the same load.

/// The image of the measures that need GCC and NetHack's source: tools/images/bench.
const BENCH_IMAGE: &str = "r64m-bench:amd64";
/// NetHack 3.6.7's source: where it is looked for if `R64M_NETHACK_SRC` does not say.
const NETHACK_SRC: &str = "target/bench/nethack-367-src.tgz";

/// A measure: its name, its image, how many rounds, and the program run each time.
struct Work {
    name: &'static str,
    image: &'static str,
    rounds: usize,
    command: &'static [&'static str],
}

const WORKS: [Work; 6] = [
    // One compilation alone: GCC's cc1 -O2 on a file of NetHack's (R070).
    Work { name: "compile", image: BENCH_IMAGE, rounds: 8, command: &["/usr/libexec/gcc/x86_64-alpine-linux-musl/14.2.0/cc1", "-quiet", "-O2", "-std=gnu17", "-w", "/bench/apply.i", "-o", "/tmp/out.s"] },
    // A small program compiled and linked: many short processes (the driver, cc1, as, ld).
    Work { name: "hello", image: BENCH_IMAGE, rounds: 10, command: &["/bin/sh", "-c", "cd /tmp && printf 'int main(void) { return 0; }\\n' > h.c && gcc -O2 h.c -o h"] },
    // NetHack built by make with one job (R030, R069).
    Work { name: "build", image: BENCH_IMAGE, rounds: 3, command: &["/bin/sh", "-c", "rm -rf /tmp/nh && cp -a /src/NetHack-3.6.7 /tmp/nh && cd /tmp/nh && make all > /dev/null 2>&1"] },
    // Python started and ended at once (R080).
    Work { name: "start", image: PYTHON, rounds: 10, command: &["/usr/local/bin/python3", "-c", "pass"] },
    // SHA-256 of 64 MB by OpenSSL, which chooses its rounds by CPUID: the one work the
    // CPU r64m says it is changes (R122).
    Work { name: "sha256", image: PYTHON, rounds: 3, command: &["/usr/local/bin/python3", "-c", "import hashlib; hashlib.sha256(b'x' * (64 << 20)).hexdigest()"] },
    // AES-256 in counter mode over 64 MB by OpenSSL, which takes the CPU's AES
    // instructions where CPUID says them (R125).
    Work { name: "aes", image: PYTHON, rounds: 5, command: &["/bin/sh", "-c", "head -c 67108864 /dev/zero | openssl enc -aes-256-ctr -K 0000000000000000000000000000000000000000000000000000000000000000 -iv 00000000000000000000000000000000 > /dev/null"] },
];

/// The load the kernel says, the mean of the last minute: a measure taken while
/// something else ran is not one (R080's spoilt round).
fn load() -> f64 {
    std::fs::read_to_string("/proc/loadavg").ok().and_then(|s| s.split_whitespace().next()?.parse().ok()).unwrap_or(-1.0)
}

/// Inside the container: each round runs the work once by each r64m named, in turn
/// (the order turned about every other round), and says how long each took.
fn bench_inside(args: &[String]) {
    let work = WORKS.iter().find(|w| Some(w.name) == args.first().map(String::as_str)).unwrap_or_else(|| fail("bench-inside WORK ROUNDS COLD R64M..."));
    let rounds: usize = args.get(1).and_then(|n| n.parse().ok()).unwrap_or(work.rounds);
    let colds: usize = args.get(2).and_then(|n| n.parse().ok()).unwrap_or(1);
    let builds = &args[3..];
    // One run of the work by r64m, timed; `cache` is its R64M_CACHE, or none.
    let run = |r64m: &str, cache: Option<&std::path::Path>| {
        let mut c = if is_runner(r64m) {
            // The work as it is (R093): an x86-64 program is given by the kernel to its
            // handler (`qemu`: QEMU's user mode), and on the arm64 image (`native`) it
            // is the host's own, its compiler where the arm64 image has it.
            let command: Vec<String> = work.command.iter().map(|a| if r64m == "native" { a.replace("x86_64-alpine-linux-musl", "aarch64-alpine-linux-musl") } else { a.to_string() }).collect();
            let mut c = Command::new(&command[0]);
            c.args(&command[1..]);
            c
        } else {
            let mut c = Command::new(format!("/r/{}", if r64m == "v1" { "a" } else { r64m }));
            c.arg("--quiet").args(work.command);
            if r64m == "v1" {
                c.env("R64M_CPU", "v1");
            }
            c
        };
        c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        match cache {
            Some(dir) => c.env("R64M_CACHE", dir),
            None => c.env_remove("R64M_CACHE"),
        };
        let begun = std::time::Instant::now();
        let status = c.status();
        (begun.elapsed().as_secs_f64(), status.is_ok_and(|s| s.success()))
    };
    // First, untimed and with no cache, one run by every r64m: in a fresh container
    // the first process pays for reading r64m and the image's files into the host's
    // memory, and that is no side's cost (R087, R088).
    for r64m in builds {
        let (took, ok) = run(r64m, None);
        println!("first {r64m} {took:.4} {ok}");
    }
    // With a cache of translations (`bench --cache`, R084): each r64m runs the work
    // `colds` times, each from an empty directory of its own, said as `cold`; the
    // rounds are warm, on the last of them.
    let base = std::env::var_os("R64M_CACHE").map(PathBuf::from);
    let mut warm: Vec<Option<PathBuf>> = vec![None; builds.len()];
    if let Some(base) = &base {
        use std::os::unix::fs::DirBuilderExt;
        for i in 0..colds {
            for (r64m, warm) in in_turn(builds.iter().zip(&mut warm), i) {
                if is_runner(r64m) {
                    continue;
                }
                let dir = base.join(format!("{r64m}-{i}"));
                let _ = std::fs::DirBuilder::new().mode(0o700).recursive(true).create(&dir);
                match run(r64m, Some(&dir)) {
                    (took, true) => println!("cold {r64m} {took:.4}"),
                    (_, false) => println!("failed {r64m} cold"),
                }
                *warm = Some(dir);
            }
        }
    }
    println!("load {:.2}", load());
    for i in 0..rounds {
        for (r64m, warm) in in_turn(builds.iter().zip(&warm), i) {
            match run(r64m, warm.as_deref()) {
                (took, true) => println!("time {r64m} {took:.4}"),
                (_, false) => println!("failed {r64m}"),
            }
        }
    }
    println!("load {:.2}", load());
}

/// The r64m of a round in turn, the order turned about every other round, so that no
/// side is always the one that runs just after the other (R088).
fn in_turn<T>(sides: impl DoubleEndedIterator<Item = T>, round: usize) -> Vec<T> {
    let mut sides: Vec<T> = sides.collect();
    if round % 2 == 1 {
        sides.reverse();
    }
    sides
}

/// Whether a side of the bench is not an r64m but the work run as it is (R093).
fn is_runner(side: &str) -> bool {
    matches!(side, "qemu" | "native")
}

/// The image a work is run in by a side: the arm64 one for `native` (the bench image's
/// arm64 build; another image by its digest, which names every platform's).
fn image_for(work: &Work, side: &str) -> (&'static str, &'static str) {
    match (side, work.image) {
        ("native", BENCH_IMAGE) => (NATIVE_IMAGE, "linux/arm64"),
        // By the arm64 build's own digest: a store that holds the image's amd64 build
        // under the list's digest will not take another platform's under it.
        ("native", PYTHON) => (PYTHON_ARM64, "linux/arm64"),
        ("native", image) => (image, "linux/arm64"),
        (_, image) => (image, "linux/amd64"),
    }
}

/// Python 3.13 by its digest (the list of every platform's), and its arm64 build's.
const PYTHON: &str = "python@sha256:e48f59cdba69a3cbd9ed2cf0f348d90d45a8d350d98134cf1070bc106ee9ed90";
const PYTHON_ARM64: &str = "python@sha256:7e9b0661d175b176a592d3969ccaf702c11b6769a485fa8b0d3769dd07bf1720";

/// The bench image for arm64, for `native` (R082, R093).
const NATIVE_IMAGE: &str = "r64m-bench:arm64";

/// The bench image, made if it is not there; `native` for the arm64 one.
fn bench_image(native: bool) {
    let (tag, platform) = if native { (NATIVE_IMAGE, "linux/arm64") } else { (BENCH_IMAGE, "linux/amd64") };
    if Command::new("docker").args(["image", "inspect", tag]).output().is_ok_and(|o| o.status.success()) {
        return;
    }
    let src = std::env::var_os("R64M_NETHACK_SRC").map(PathBuf::from).unwrap_or_else(|| root().join(NETHACK_SRC));
    if !src.exists() {
        fail(format_args!("{}: NetHack 3.6.7's source is needed (https://www.nethack.org/download/3.6.7/nethack-367-src.tgz, sha256 98cf67df...), put there or named by R64M_NETHACK_SRC", src.display()));
    }
    let context = root().join("target/bench/context");
    std::fs::create_dir_all(&context).unwrap_or_else(|e| fail(format_args!("{}: {e}", context.display())));
    for (from, to) in [(root().join("tools/images/bench/Dockerfile"), "Dockerfile"), (src, "nethack-367-src.tgz")] {
        std::fs::copy(&from, context.join(to)).unwrap_or_else(|e| fail(format_args!("{}: {e}", from.display())));
    }
    must(Command::new("docker").args(["build", "--platform", platform, "--tag", tag]).arg(&context));
}

/// The least, the median and the most of some times.
fn spread(times: &mut [f64]) -> (f64, f64, f64) {
    times.sort_by(|a, b| a.total_cmp(b));
    let n = times.len();
    let median = if n % 2 == 1 { times[n / 2] } else { (times[n / 2 - 1] + times[n / 2]) / 2.0 };
    (times[0], median, times[n - 1])
}

fn bench(mut args: Vec<String>) -> bool {
    // Another r64m (a file), and or the work as it is: `qemu` (QEMU's user mode, as the
    // kernel's handler of x86-64), `native` (the same work built for arm64): R093.
    let sides: Vec<String> = option(&mut args, "--against").map(|v| v.split(',').map(str::to_string).collect()).unwrap_or_default();
    let against = sides.iter().find(|s| !is_runner(s) && *s != "v1").map(PathBuf::from);
    // With `--this FILE`, that r64m is measured as this tree's, and nothing is built:
    // the xtask that runs is the one staged (a host with no Rust, R082).
    let this = option(&mut args, "--this").map(PathBuf::from);
    // With a cache of translations in the container (ADR 0021): the rounds are
    // warm, after one cold run of each r64m (R084). An r64m without it ignores it.
    let cache = args.iter().position(|a| a == "--cache").map(|i| args.remove(i)).is_some();
    let rounds: Option<usize> = option(&mut args, "--rounds").map(|n| n.parse().unwrap_or_else(|_| fail("--rounds N")));
    // How many cold runs of each r64m, each from an empty cache (R088).
    let colds: usize = option(&mut args, "--cold").map_or(1, |n| n.parse().unwrap_or_else(|_| fail("--cold N")));
    if let Some(unknown) = args.iter().find(|a| !WORKS.iter().any(|w| w.name == a.as_str())) {
        fail(format_args!("no work named {unknown}: there are {}", WORKS.iter().map(|w| w.name).collect::<Vec<_>>().join(", ")));
    }
    let (r64m, xtask) = match &this {
        Some(file) => (file.clone(), std::env::current_exe().unwrap_or_else(|e| fail(format_args!("this xtask: {e}")))),
        None => {
            must(cargo().args(["build", "--release", "--target", LINUX]));
            must(cargo().args(["build", "--release", "--manifest-path", "xtask/Cargo.toml", "--target", LINUX]));
            (root().join("target").join(LINUX).join("release/r64m"), root().join("xtask/target").join(LINUX).join("release/xtask"))
        }
    };
    let stage = root().join("target/bench/stage");
    std::fs::create_dir_all(&stage).unwrap_or_else(|e| fail(format_args!("{}: {e}", stage.display())));
    let mut files = vec![(r64m, "a"), (xtask, "xtask")];
    if let Some(b) = &against {
        files.push((b.clone(), "b"));
    }
    for (from, to) in files {
        std::fs::copy(&from, stage.join(to)).unwrap_or_else(|e| fail(format_args!("{}: {e}", from.display())));
    }
    let mut builds: Vec<&str> = if against.is_some() { vec!["a", "b"] } else { vec!["a"] };
    // `v1`: this tree's r64m as the CPU it was until R120 (`R64M_CPU=v1`), in turn (R121).
    builds.extend(["v1", "qemu", "native"].into_iter().filter(|r| sides.iter().any(|s| s == r)));
    let label = |build: &str, how: &str| match build {
        "a" => format!("this{how}"),
        "v1" => format!("this --cpu=v1{how}"),
        "b" => format!("{}{how}", against.as_ref().map(|p| p.display().to_string()).unwrap_or_default()),
        other => other.to_string(),
    };
    let rev = Command::new("git").args(["rev-parse", "--short", "HEAD"]).current_dir(root()).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let host = Command::new("uname").args(["-sm"]).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut history = String::new();
    let mut ok = true;
    println!("{:<8} {:<6} {:>3} {:>9} {:>9} {:>9} {:>7} {:>9}", "work", "r64m", "n", "least s", "median s", "most s", "spread", "load");
    for work in WORKS.iter().filter(|w| args.is_empty() || args.iter().any(|a| a == w.name)) {
        let n = rounds.unwrap_or(work.rounds).to_string();
        // The sides that run in the x86-64 image together, round by round, and
        // `native` in the arm64 one: a container for each.
        let mut text = String::new();
        let mut stderr = String::new();
        for group in [builds.iter().copied().filter(|b| *b != "native").collect::<Vec<_>>(), builds.iter().copied().filter(|b| *b == "native").collect()] {
            let Some(&first) = group.first() else { continue };
            let (image, platform) = image_for(work, first);
            if work.image == BENCH_IMAGE {
                bench_image(first == "native");
            }
            let mut c = Command::new("docker");
            c.args(["run", "--rm", "--platform", platform]).arg("-v").arg(format!("{}:/r:ro", stage.display()));
            if cache {
                c.args(["-e", "R64M_CACHE=/var/cache/r64m"]);
            }
            c.args(["--entrypoint", "/r/xtask", image, "bench-inside", work.name, &n, &colds.to_string()]).args(&group);
            eprintln!("xtask: {c:?}");
            let out = c.output().unwrap_or_else(|e| fail(format_args!("docker: {e}")));
            text += &String::from_utf8_lossy(&out.stdout);
            stderr += &String::from_utf8_lossy(&out.stderr);
        }
        let loads: Vec<String> = text.lines().filter_map(|l| l.strip_prefix("load ")).map(str::to_string).collect();
        let mut medians = Vec::new();
        for build in &builds {
            let mut times: Vec<f64> = text.lines().filter_map(|l| l.strip_prefix("time ")?.strip_prefix(build)?.trim().parse().ok()).collect();
            let failed = text.lines().filter(|l| l.strip_prefix("failed ").and_then(|l| l.split(' ').next()) == Some(build)).count();
            if times.is_empty() || failed > 0 {
                ok = false;
                eprintln!("xtask: {} by {build}: {failed} runs failed\n{text}{stderr}", work.name);
                continue;
            }
            let (least, median, most) = spread(&mut times);
            medians.push((*build, median));
            println!("{:<8} {:<6} {:>3} {:>9.3} {:>9.3} {:>9.3} {:>6.1}% {:>9}", work.name, build, times.len(), least, median, most, 100.0 * (most - least) / median, loads.join("→"));
            history += &format!("{when},{rev},{host},{},{},{},{least:.4},{median:.4},{most:.4},{}\n", work.name, label(build, if cache && !is_runner(build) { ", cache warm" } else { "" }), times.len(), loads.join(" "));
        }
        if let Some(&(_, a)) = medians.iter().find(|(b, _)| *b == "a") {
            for &(build, m) in medians.iter().filter(|(b, _)| *b != "a") {
                println!("{:<8} {:<10} {:>36.3}", work.name, format!("{build} / a"), m / a);
            }
        }
        // The cold runs, each from an empty cache, as a line of their own (R088).
        let mut cold_medians = Vec::new();
        for build in builds.iter().filter(|_| cache) {
            let mut times: Vec<f64> = text.lines().filter_map(|l| l.strip_prefix("cold ")?.strip_prefix(build)?.trim().parse().ok()).collect();
            if times.is_empty() {
                continue;
            }
            let (least, median, most) = spread(&mut times);
            cold_medians.push(median);
            println!("{:<8} {:<6} {:>3} {:>9.3} {:>9.3} {:>9.3} {:>6.1}%", work.name, format!("{build} cold"), times.len(), least, median, most, 100.0 * (most - least) / median);
            history += &format!("{when},{rev},{host},{},{},{},{least:.4},{median:.4},{most:.4},\n", work.name, label(build, ", cache cold"), times.len());
        }
        if let [a, b] = cold_medians[..] {
            println!("{:<8} b / a cold {:>35.3}", work.name, b / a);
        }
        // The untimed first runs, for seeing what they cost.
        for line in text.lines().filter(|l| l.starts_with("first ")) {
            println!("{:<8} {line}", work.name);
        }
    }
    let file = root().join("target/bench/history.csv");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&file) {
        let _ = f.write_all(history.as_bytes());
    }
    eprintln!("xtask: written to {}", file.display());
    ok
}

/// Whether what is to be tested is of documents only: the paths a push to `main`
/// is not run for (`paths-ignore` in .github/workflows/ci.yml), kept the same here.
fn of_documents(path: &str) -> bool {
    path.starts_with("docs/") || path.ends_with(".md") || path == "LICENSE"
}

/// For CI: says `code=true` or `code=false` (to `$GITHUB_OUTPUT` when it is set):
/// whether the commit checked out changes anything but documents. A pull request's
/// commit is GitHub's merge of it into `main`, and its first parent is `main`; a
/// commit with one parent, or none that can be read, is taken as code.
fn changed() {
    let parents = Command::new("git").args(["rev-list", "--parents", "-n", "1", "HEAD"]).output();
    let merge = parents.as_ref().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().count() == 3);
    let names = Command::new("git").args(["diff", "--name-only", "HEAD^1", "HEAD"]).output();
    let code = match names {
        Ok(o) if merge && o.status.success() => {
            let names = String::from_utf8_lossy(&o.stdout).into_owned();
            for name in names.lines() {
                eprintln!("xtask: changed: {name}");
            }
            names.lines().any(|name| !of_documents(name))
        }
        _ => true,
    };
    let line = format!("code={code}\n");
    print!("{line}");
    if let Some(file) = std::env::var_os("GITHUB_OUTPUT") {
        use std::io::Write;
        let written = std::fs::OpenOptions::new().append(true).open(&file).and_then(|mut f| f.write_all(line.as_bytes()));
        written.unwrap_or_else(|e| fail(format_args!("$GITHUB_OUTPUT: {e}")));
    }
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        fail("test | guest | changed | images | container | suites | ci | install | uninstall | status | waits | bench | oracle | vectors (see xtask/src/main.rs)");
    }
    let command = args.remove(0);
    let ok = match command.as_str() {
        "test" => test(&args),
        "guest" => guest(),
        "changed" => {
            changed();
            true
        }
        "images" => {
            images(&args);
            true
        }
        "container" => container(args),
        "suites" => suites::suites(args),
        "bench" => bench(args),
        "bench-inside" => {
            bench_inside(&args);
            true
        }
        "install" => in_the_kernels_world("registers"),
        "uninstall" => in_the_kernels_world("unregisters"),
        "status" => in_the_kernels_world("says"),
        "oracle" => oracle::oracle(args),
        "vectors" => oracle::vectors(args),
        "approx" => oracle::approx(&args),
        "strings" => oracle::strings(&args),
        "half" => oracle::half(&args),
        "float" => oracle::float(&args),
        "cpuid" => oracle::cpuid(),
        "step" => oracle::step(&args),
        "waits" => {
            print!("{}", who_waits());
            true
        }
        "registers" | "unregisters" | "says" => {
            in_the_container(&command);
            true
        }
        "ci" => {
            let ways = option(&mut args, "--ways").unwrap_or_else(|| "jit".to_string());
            // Each is run even if one before failed: one run says all that is wrong.
            let mut ok = test(&[]);
            ok &= guest();
            if Command::new("docker").arg("version").output().is_ok_and(|o| o.status.success()) {
                ok &= container(vec!["--ways".to_string(), ways]);
            } else {
                eprintln!("xtask: no Docker here: the container tests were not run");
            }
            ok
        }
        other => fail(format_args!("no command {other}")),
    };
    exit(if ok { 0 } else { 1 })
}
