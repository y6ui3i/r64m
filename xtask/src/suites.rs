//! `cargo xtask suites [--hal [--take]] [NAME ...]`: real software's own test suites
//! (tools/suites), each built from its source and run in its images, and what it
//! printed held to what hal printed (R170 to R173).
//!
//! The sources are fetched by their URLs into `target/suites/sources` and taken
//! only if their SHA-256 is the one kept here. A container is given them as `/s`
//! and the suite's folder of `tools/suites` as `/t`, and runs `sh /t/run.sh`; what
//! the script prints on its standard output is the answer.
//!
//! By default each runs under r64m by the JIT, here, and is held to hal's answer.
//! With `--hal` it runs on hal (an ssh name, or `R64M_HAL`) three times instead:
//! the three must be alike, and are held to the answer kept, or with `--take`
//! become it.

use super::{fail, root, stage};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Source {
    file: &'static str,
    url: &'static str,
    sha256: &'static str,
}

/// An image a suite runs in: the name of its answer (`hal-NAME.txt`), the image's
/// tag here, and on hal.
struct Image {
    answer: &'static str,
    here: &'static str,
    hal: &'static str,
}

struct Suite {
    name: &'static str,
    sources: &'static [Source],
    images: &'static [Image],
    /// More of `docker run`'s options.
    docker: &'static [&'static str],
    /// How long one run may take under r64m, in seconds; on hal a quarter.
    limit: u64,
}

const LUA: Source = Source { file: "lua-5.4.7.tar.gz", url: "https://www.lua.org/ftp/lua-5.4.7.tar.gz", sha256: "9fbf5e28ef86c69858f6d3d34eccc32e911c1a28b4120ff3e84aaa70cfbf1e30" };
const LUA_TESTS: Source = Source { file: "lua-5.4.7-tests.tar.gz", url: "https://www.lua.org/tests/lua-5.4.7-tests.tar.gz", sha256: "8a4898ffe4c7613c8009327a0722db7a41ef861d526c77c5b46114e59ebf811e" };
const ZLIB: Source = Source { file: "zlib-1.3.1.tar.gz", url: "https://zlib.net/fossils/zlib-1.3.1.tar.gz", sha256: "9a93b2b7dfdac77ceba5a558a580e74667dd6fede4585b91eefb60f03b72df23" };
const SQLITE: Source = Source { file: "sqlite-src-3500400.zip", url: "https://www.sqlite.org/2025/sqlite-src-3500400.zip", sha256: "b7b4dc060f36053902fb65b344bbbed592e64b2291a26ac06fe77eec097850e9" };
const PYTHON: Source = Source { file: "Python-3.13.9.tgz", url: "https://www.python.org/ftp/python/3.13.9/Python-3.13.9.tgz", sha256: "c4c066af19c98fb7835d473bebd7e23be84f6e9874d47db9e39a68ee5d0ce35c" };

/// Alpine with GCC (musl) and Debian with GCC (glibc), the cases' images; and
/// `r64m-suites`, Debian with what SQLite and Python build against.
const ALPINE: Image = Image { answer: "alpine", here: "r64m-test-gcc:amd64", hal: "e136-gcc:amd64" };
const DEBIAN: Image = Image { answer: "debian", here: "r64m-test-glibc:amd64", hal: "r64m-test-glibc:amd64" };
const SUITES_IMAGE: Image = Image { answer: "debian", here: "r64m-suites:amd64", hal: "r64m-suites:amd64" };

/// As a user that is not root (the tests of what may not be written fail as root),
/// and with hal's Docker's limit of descriptors (with more, a test of running out of
/// them is not reached).
const AS_A_USER: &[&str] = &["--user", "1000:1000", "--ulimit", "nofile=1024:524288"];

const SUITES: [Suite; 4] = [
    Suite { name: "lua", sources: &[LUA, LUA_TESTS], images: &[ALPINE, DEBIAN], docker: &[], limit: 3600 },
    Suite { name: "zlib", sources: &[ZLIB, LUA], images: &[ALPINE, DEBIAN], docker: &[], limit: 1800 },
    Suite { name: "sqlite", sources: &[SQLITE], images: &[SUITES_IMAGE], docker: AS_A_USER, limit: 7200 },
    Suite { name: "python", sources: &[PYTHON], images: &[SUITES_IMAGE], docker: AS_A_USER, limit: 14400 },
];

fn hal() -> String {
    std::env::var("R64M_HAL").unwrap_or_else(|_| "hal".to_string())
}

/// The SHA-256 of a file, by the system's own tool (this crate has no dependencies).
fn sha256(file: &Path) -> Option<String> {
    for (tool, args) in [("sha256sum", &[][..]), ("shasum", &["-a", "256"][..])] {
        if let Ok(out) = Command::new(tool).args(args).arg(file).output() {
            if out.status.success() {
                return String::from_utf8_lossy(&out.stdout).split_whitespace().next().map(str::to_string);
            }
        }
    }
    None
}

/// The folder of sources, with each the suites named need, fetched if it is not
/// there and checked either way.
fn sources(suites: &[&Suite]) -> PathBuf {
    let dir = root().join("target/suites/sources");
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| fail(format_args!("{}: {e}", dir.display())));
    for source in suites.iter().flat_map(|s| s.sources) {
        let file = dir.join(source.file);
        if !file.exists() {
            let part = dir.join(format!("{}.part", source.file));
            eprintln!("xtask: fetching {}", source.url);
            let ok = Command::new("curl").args(["-fsSL", "-o"]).arg(&part).arg(source.url).status().is_ok_and(|s| s.success());
            if !ok {
                let _ = std::fs::remove_file(&part);
                fail(format_args!("{}: not fetched", source.url));
            }
            std::fs::rename(&part, &file).unwrap_or_else(|e| fail(format_args!("{}: {e}", file.display())));
        }
        match sha256(&file) {
            Some(sum) if sum == source.sha256 => {}
            Some(sum) => fail(format_args!("{}: its SHA-256 is {sum}, not {}: remove it to fetch it again", file.display(), source.sha256)),
            None => fail("no sha256sum or shasum here"),
        }
    }
    dir
}

/// Runs the command for `limit` seconds at most, its standard output into `out`;
/// past them the container named is ended (by `kill`, a command too). Whether it
/// ended, and how.
fn run_within(c: &mut Command, out: &Path, limit: u64, kill: &mut Command) -> Option<i32> {
    eprintln!("xtask: {c:?} ({limit} seconds at most)");
    let file = std::fs::File::create(out).unwrap_or_else(|e| fail(format_args!("{}: {e}", out.display())));
    let mut child = c.stdout(file).spawn().unwrap_or_else(|e| fail(format_args!("{c:?}: {e}")));
    let begun = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code().unwrap_or(-1)),
            Ok(None) if begun.elapsed().as_secs() > limit => break,
            Ok(None) => std::thread::sleep(std::time::Duration::from_secs(1)),
            Err(e) => fail(format_args!("{c:?}: {e}")),
        }
    }
    eprintln!("xtask: not ended in {limit} seconds: ended");
    let _ = kill.stdout(Stdio::null()).stderr(Stdio::null()).status();
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// What differs between two files, as `diff -u` says it, at most `lines` of it.
fn differ(kept: &Path, got: &Path, lines: usize) -> Option<String> {
    let out = Command::new("diff").arg("-u").arg(kept).arg(got).output().ok()?;
    if out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut said: Vec<&str> = text.lines().take(lines).collect();
    if text.lines().count() > lines {
        said.push("...");
    }
    Some(said.join("\n"))
}

/// The image's layers here and on hal, which are the same where the image is the
/// same: the answer was taken in hal's.
fn same_layers(image: &Image) -> bool {
    let format = "{{json .RootFS.Layers}}";
    let here = Command::new("docker").args(["image", "inspect", "-f", format, image.here]).output();
    let there = Command::new("ssh").arg(hal()).arg(format!("docker image inspect -f '{format}' {}", image.hal)).output();
    match (here, there) {
        (Ok(a), Ok(b)) => a.status.success() && b.status.success() && a.stdout == b.stdout,
        _ => false,
    }
}

pub fn suites(mut args: Vec<String>) -> bool {
    let on_hal = take_flag(&mut args, "--hal");
    let take = take_flag(&mut args, "--take");
    if take && !on_hal {
        fail("--take is of --hal: the answers are hal's");
    }
    if let Some(unknown) = args.iter().find(|a| !SUITES.iter().any(|s| s.name == *a)) {
        let names: Vec<&str> = SUITES.iter().map(|s| s.name).collect();
        fail(format_args!("no suite named {unknown}: there are {}", names.join(", ")));
    }
    let chosen: Vec<&Suite> = SUITES.iter().filter(|s| args.is_empty() || args.contains(&s.name.to_string())).collect();
    let dir = sources(&chosen);
    let out_dir = root().join("target/suites/out");
    std::fs::create_dir_all(&out_dir).unwrap_or_else(|e| fail(format_args!("{}: {e}", out_dir.display())));
    let stage = if on_hal { None } else { Some(stage()) };
    if on_hal {
        to_hal(&chosen, &dir);
    }
    let mut ok = true;
    let mut said = Vec::new();
    for suite in &chosen {
        for image in suite.images {
            let kept = root().join("tools/suites").join(suite.name).join(format!("hal-{}.txt", image.answer));
            let what = format!("{} in {}", suite.name, if on_hal { image.hal } else { image.here });
            let (passed, line) = if let Some(stage) = &stage {
                here(suite, image, stage, &dir, &out_dir, &kept)
            } else {
                there(suite, image, &out_dir, &kept, take)
            };
            ok &= passed;
            said.push(format!("{}: {what}{line}", if passed { "pass" } else { "FAIL" }));
        }
    }
    for line in said {
        eprintln!("xtask: {line}");
    }
    ok
}

fn take_flag(args: &mut Vec<String>, name: &str) -> bool {
    let at = args.iter().position(|a| a == name);
    at.map(|i| args.remove(i)).is_some()
}

/// One run under r64m by the JIT, here.
fn here(suite: &Suite, image: &Image, stage: &Path, dir: &Path, out_dir: &Path, kept: &Path) -> (bool, String) {
    if !same_layers(image) {
        eprintln!("xtask: {} is not hal's {} layer for layer: the answer was taken in that", image.here, image.hal);
    }
    let name = format!("r64m-suite-{}-{}", suite.name, image.answer);
    let out = out_dir.join(format!("{}-{}.txt", suite.name, image.answer));
    let mut c = Command::new("docker");
    c.args(["run", "--rm", "--name", &name, "--platform", "linux/amd64"]).args(suite.docker);
    c.arg("-v").arg(format!("{}:/r:ro", stage.display()));
    c.arg("-v").arg(format!("{}:/s:ro", dir.display()));
    c.arg("-v").arg(format!("{}:/t:ro", root().join("tools/suites").join(suite.name).display()));
    c.args(["--entrypoint", "/r/r64m", image.here, "/bin/sh", "/t/run.sh"]);
    let begun = std::time::Instant::now();
    let ended = run_within(&mut c, &out, suite.limit, Command::new("docker").args(["kill", &name]));
    let took = format!(" ({} s)", begun.elapsed().as_secs());
    match ended {
        None => (false, format!(": not ended in {} seconds", suite.limit)),
        Some(_) => match differ(kept, &out, 60) {
            None => (true, took),
            Some(diff) => {
                eprintln!("xtask: {} under r64m is not hal's:\n{diff}", suite.name);
                (false, format!("{took}: not hal's answer ({})", out.display()))
            }
        },
    }
}

/// The sources and the scripts copied to hal, where a source is not there already
/// with its SHA-256.
fn to_hal(suites: &[&Suite], dir: &Path) {
    let host = hal();
    let ssh = |command: &str| Command::new("ssh").arg(&host).arg(command).output().unwrap_or_else(|e| fail(format_args!("ssh {host}: {e}")));
    if !ssh("mkdir -p /tmp/r64m-suites/s /tmp/r64m-suites/t").status.success() {
        fail(format_args!("{host}: not reached"));
    }
    for source in suites.iter().flat_map(|s| s.sources) {
        let there = ssh(&format!("sha256sum /tmp/r64m-suites/s/{} 2>/dev/null", source.file));
        if String::from_utf8_lossy(&there.stdout).starts_with(source.sha256) {
            continue;
        }
        let ok = Command::new("scp").arg("-q").arg(dir.join(source.file)).arg(format!("{host}:/tmp/r64m-suites/s/")).status().is_ok_and(|s| s.success());
        if !ok {
            fail(format_args!("{}: not copied to {host}", source.file));
        }
    }
    for suite in suites {
        let ok = Command::new("scp").args(["-q", "-r"]).arg(root().join("tools/suites").join(suite.name)).arg(format!("{host}:/tmp/r64m-suites/t/")).status().is_ok_and(|s| s.success());
        if !ok {
            fail(format_args!("{}: not copied to {host}", suite.name));
        }
    }
}

/// Three runs on hal, which must be alike; held to the answer, or made it.
fn there(suite: &Suite, image: &Image, out_dir: &Path, kept: &Path, take: bool) -> (bool, String) {
    let host = hal();
    let name = format!("r64m-suite-{}-{}", suite.name, image.answer);
    let mut outs = Vec::new();
    for round in 1..=3 {
        let out = out_dir.join(format!("{}-{}-hal-{round}.txt", suite.name, image.answer));
        let command = format!(
            "docker run --rm --name {name} {} -v /tmp/r64m-suites/s:/s:ro -v /tmp/r64m-suites/t/{}:/t:ro {} sh /t/run.sh",
            suite.docker.join(" "),
            suite.name,
            image.hal
        );
        let limit = suite.limit / 4;
        if run_within(Command::new("ssh").arg(&host).arg(&command), &out, limit, Command::new("ssh").arg(&host).arg(format!("docker kill {name}"))).is_none() {
            return (false, format!(": run {round} not ended in {limit} seconds"));
        }
        outs.push(out);
    }
    for other in &outs[1..] {
        if let Some(diff) = differ(&outs[0], other, 40) {
            eprintln!("xtask: {} on {host} is not alike from run to run:\n{diff}", suite.name);
            return (false, ": not alike from run to run".to_string());
        }
    }
    if take {
        std::fs::copy(&outs[0], kept).unwrap_or_else(|e| fail(format_args!("{}: {e}", kept.display())));
        return (true, format!(": taken into {}", kept.display()));
    }
    match differ(kept, &outs[0], 60) {
        None => (true, String::new()),
        Some(diff) => {
            eprintln!("xtask: {} on {host} is not the answer kept:\n{diff}", suite.name);
            (false, ": not the answer kept".to_string())
        }
    }
}
