//! Every row of the instruction table held to the real CPU (ADR 0022, point 4; R103).
//!
//! `r64m --rows` lists the rows. For each, `vectors/gen.rs` makes a program that runs
//! the row's instruction over many operands; `tests/vectors/NAME.trace.gz` is that
//! program's trace taken on an x86-64 machine by the oracle (`cargo xtask vectors
//! HOST`). A row is right when `r64m --trace-ymm` prints that trace, byte for byte.
//! A row with no trace fails: the table is the list of what is to be tested.

#[path = "vectors/gen.rs"]
mod generator;

use libtest_mimic::{Arguments, Failed, Trial};
use std::path::Path;
use std::process::Command;

/// Rows by their case's name that are held another way, and how.
const BY_HAND: [(&str, &str); 5] = [
    ("v_0f_0_77", "emms: the case v_mmx; vzeroupper and vzeroall: the case v_vzero"),
    ("v_0f_0_ae", "group 15: the trace x_fxsave, written by hand"),
    ("v_0f_1_ae", "group 15: the trace x_fxsave, written by hand"),
    ("v_0f_2_ae", "group 15: the trace x_fxsave, written by hand"),
    ("v_0f_3_ae", "group 15: the trace x_fxsave, written by hand"),
];

/// Rows known not to be the real CPU's yet, and what each waits for.
const NOT_YET: [(&str, &str); 0] = [];

fn output(cmd: &mut Command) -> Result<Vec<u8>, Failed> {
    let out = cmd.output().map_err(|e| format!("{cmd:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{cmd:?}: {}\n{}", out.status, String::from_utf8_lossy(&out.stderr).trim_end()).into());
    }
    Ok(out.stdout)
}

fn case(name: &str, row: &generator::Row, cpu: Option<&str>) -> Result<(), Failed> {
    let program = generator::program(row).ok_or("no program is made for this row")?;
    held(name, &format!("{} (0F map `{}`, prefix {}, opcode {:02X})", row.name, row.map, row.pp, row.op), program, cpu)
}

/// A trace without the three registers that hold addresses in a signal's frame.
fn without_the_frame(trace: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(trace);
    let lines: Vec<String> = text.lines().map(|line| line.split(' ').filter(|field| !["RSP=", "RDX=", "RSI="].iter().any(|r| field.starts_with(r))).collect::<Vec<_>>().join(" ")).collect();
    (lines.join("\n") + "\n").into_bytes()
}

/// A program's trace by r64m, as the CPU named if one is (`--cpu=`), against the one
/// kept from the real machine.
fn held(name: &str, what: &str, program: Vec<u8>, cpu: Option<&str>) -> Result<(), Failed> {
    let built = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&built, program).map_err(|e| format!("{}: {e}", built.display()))?;
    let kept = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors").join(format!("{name}.trace.gz"));
    if !kept.exists() {
        return Err(format!("no trace from the real machine for {what} ({name}): `cargo xtask vectors HOST{}` takes it", cpu.map(|c| format!(" --cpu={c}")).unwrap_or_default()).into());
    }
    let expected = output(Command::new("gzip").arg("-dc").arg(&kept))?;
    let mut out = Command::new(env!("CARGO_BIN_EXE_r64m")).args(cpu.map(|c| format!("--cpu={c}"))).arg("--trace-ymm").arg(&built).output().map_err(|e| format!("r64m: {e}"))?;
    // A later CPU's case that ends instructions in signals (R237): its trace is
    // from a machine later than the one r64m is asked to be (a Granite Rapids,
    // R232), whose signal frame is longer, so the handler's RSP, and RDX and RSI,
    // which it enters with addresses in the frame, are not r64m's. Those three are
    // left out, until the trace is taken on the CPU itself.
    let expected = if cpu.is_some() && name.starts_with("v_refused") {
        out.stdout = without_the_frame(&out.stdout);
        without_the_frame(&expected)
    } else {
        expected
    };
    if out.stdout == expected && out.status.code() == Some(0) {
        return Ok(());
    }
    // Where the two part: the line, and the fields that differ.
    let (expected, got) = (String::from_utf8_lossy(&expected), String::from_utf8_lossy(&out.stdout));
    let (mut e, mut g) = (expected.lines(), got.lines());
    let mut line = 1;
    let mut differ = 0;
    let mut first = String::new();
    loop {
        match (e.next(), g.next()) {
            (Some(a), Some(b)) if a == b => {}
            (Some(a), Some(b)) => {
                differ += 1;
                if first.is_empty() {
                    let fields: Vec<String> = a.split(' ').zip(b.split(' ')).filter(|(x, y)| x != y).map(|(x, y)| format!("{x} -> {}", y.split_once('=').map_or(y, |(_, v)| v))).collect();
                    first = format!("line {line}: {}", if fields.is_empty() { format!("the real machine's `{}`, r64m's `{}`", &a[a.len().min(330)..], &b[b.len().min(330)..]) } else { fields.join(", ") });
                }
            }
            (Some(_), None) => {
                first = if first.is_empty() { format!("r64m stopped after line {}", line - 1) } else { first };
                break;
            }
            (None, Some(_)) => {
                first = if first.is_empty() { format!("r64m went on after the trace's last line, {}", line - 1) } else { first };
                break;
            }
            (None, None) => break,
        }
        line += 1;
    }
    Err(format!("{what}: {differ} lines differ; {first}\n  r64m ended with {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim_end()).into())
}

/// The rows, for a test that needs one.
fn rows_again() -> Vec<generator::Row> {
    let listed = Command::new(env!("CARGO_BIN_EXE_r64m")).arg("--rows").output().expect("r64m --rows");
    generator::rows(&String::from_utf8_lossy(&listed.stdout))
}

fn main() {
    let args = Arguments::from_args();
    let listed = Command::new(env!("CARGO_BIN_EXE_r64m")).arg("--rows").output().expect("r64m --rows");
    let rows = generator::rows(&String::from_utf8_lossy(&listed.stdout));
    assert!(!rows.is_empty(), "r64m --rows listed nothing");
    let mut trials = Vec::new();
    let others = generator::others(&rows);
    // The rows a Haswell added (R233), which r64m has as `--cpu=haswell`: their
    // traces are from a machine that has them (R232), and r64m is held to them
    // with the option. The Ivy Bridge's rows, and what it refuses, are held without.
    let listed = Command::new(env!("CARGO_BIN_EXE_r64m")).args(["--cpu=haswell", "--rows"]).output().expect("r64m --cpu=haswell --rows");
    // A row with more forms as that CPU (AVX2's 256 bits, R235) has a second trace,
    // of all its forms, held with the option; its first is held without.
    let later = generator::later(&rows, generator::rows(&String::from_utf8_lossy(&listed.stdout)), "haswell");
    assert!(!later.is_empty(), "r64m --cpu=haswell --rows listed nothing more");
    // (But for the rows that read their operands themselves, the gathers of R237:
    // no case is made from such a row, and theirs are among the others below.)
    for (name, row) in later.into_iter().filter(|(_, row)| row.ops != "Own") {
        trials.push(Trial::test(format!("{name} {} (a Haswell's)", row.name), move || case(&name, &row, Some("haswell"))));
    }
    for other in generator::others_of_haswell() {
        // (As below: a case that ends instructions in signals is for Linux.)
        let signals = other.name.starts_with("v_refused") && cfg!(not(target_os = "linux"));
        trials.push(Trial::test(format!("{} {} (a Haswell's)", other.name, other.what), move || held(other.name, other.what, other.program, Some("haswell"))).with_ignored_flag(signals));
    }
    for row in rows {
        let name = row.case();
        let by_hand = BY_HAND.iter().find(|(n, _)| *n == name);
        let waits = NOT_YET.iter().find(|(n, _)| *n == name);
        let label = match (by_hand, waits) {
            (Some((_, how)), _) => format!("{name} {} (held by {how})", row.name),
            (_, Some((_, what))) => format!("{name} {} (waits for {what})", row.name),
            _ => format!("{name} {}", row.name),
        };
        trials.push(Trial::test(label, move || case(&row.case(), &row, None)).with_ignored_flag(by_hand.is_some() || waits.is_some()));
    }
    // And the cases that are not made from rows.
    for other in others {
        // The cases that end instructions in signals (R119) are for where r64m gives
        // the guest signals, which is Linux.
        let signals = other.name.starts_with("v_refused") && cfg!(not(target_os = "linux"));
        trials.push(Trial::test(format!("{} {}", other.name, other.what), move || held(other.name, other.what, other.program, None)).with_ignored_flag(signals));
    }
    // `--cpu=v1` (R120): a row the older CPU has runs as it does without the option
    // (one of MMX registers: the case of a row of XMM registers has its VEX forms
    // too, which the older CPU has not),
    // and a row it has not is no instruction, said with its bytes.
    trials.push(Trial::test("--cpu=v1: PADDB of MMX registers has the trace it has without", || {
        let row = rows_again().into_iter().find(|r| r.case() == "v_0f_0_fc").ok_or("no row for PADDB")?;
        let built = Path::new(env!("CARGO_TARGET_TMPDIR")).join("v1_paddb");
        std::fs::write(&built, generator::program(&row).ok_or("no program")?).map_err(|e| e.to_string())?;
        let kept = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/v_0f_0_fc.trace.gz");
        let expected = output(Command::new("gzip").arg("-dc").arg(&kept))?;
        let out = Command::new(env!("CARGO_BIN_EXE_r64m")).args(["--cpu=v1", "--trace-ymm"]).arg(&built).output().map_err(|e| e.to_string())?;
        if out.stdout != expected || !out.status.success() {
            return Err("the trace under --cpu=v1 is not the real machine's".into());
        }
        Ok(())
    }));
    trials.push(Trial::test("--cpu=v1: PSHUFB is no instruction", || {
        let row = rows_again().into_iter().find(|r| r.case() == "v_0f38_1_00").ok_or("no row for PSHUFB")?;
        let built = Path::new(env!("CARGO_TARGET_TMPDIR")).join("v1_pshufb");
        std::fs::write(&built, generator::program(&row).ok_or("no program")?).map_err(|e| e.to_string())?;
        let out = Command::new(env!("CARGO_BIN_EXE_r64m")).args(["--cpu=v1", "--interpret"]).arg(&built).output().map_err(|e| e.to_string())?;
        let said = String::from_utf8_lossy(&out.stderr);
        if out.status.success() || !said.contains("not an instruction of the CPU r64m is asked to be (--cpu=v1): 66 0F 38 00") {
            return Err(format!("{}: {said}", out.status).into());
        }
        Ok(())
    }));
    // The rows that are in blocks in their legacy forms and behind VEX at 128 bits
    // (R123 to R129): each one's program by blocks made at once, every block checked
    // against the interpreter, which the traces hold to the real machine. And for
    // the first list, that no instruction of the row was left to the interpreter but
    // those of 256 bits. (AES's and PCLMULQDQ are in blocks only where the host has
    // Arm's own: elsewhere that is not asked of them.)
    trials.push(Trial::test("the rows translated, by blocks checked against the interpreter", || {
        const IN_BLOCKS: &[&str] = &[
            "v_0f_1_6f", "v_0f_2_6f", "v_0f_1_7f", "v_0f_2_7f", "v_0f_1_e7", "v_0f_1_db", "v_0f_1_df", "v_0f_1_eb", "v_0f_1_ef",
            "v_0f_1_60", "v_0f_1_61", "v_0f_1_62", "v_0f_1_64", "v_0f_1_65", "v_0f_1_66", "v_0f_1_68", "v_0f_1_69", "v_0f_1_6a",
            "v_0f_1_6c", "v_0f_1_6d", "v_0f_1_70", "v_0f_1_71", "v_0f_1_72", "v_0f_1_73", "v_0f_1_74", "v_0f_1_75", "v_0f_1_76",
            "v_0f_1_d4", "v_0f_1_da", "v_0f_1_de", "v_0f_1_f4", "v_0f_1_f8", "v_0f_1_fb", "v_0f_1_fc", "v_0f_1_fd", "v_0f_1_fe",
            "v_0f38_1_00", "v_0f3a_1_0f",
            // AES's four and PCLMULQDQ (R125).
            "v_0f38_1_dc", "v_0f38_1_dd", "v_0f38_1_de", "v_0f38_1_df", "v_0f3a_1_44",
            // The moves of floats that nothing stops (R126, R127).
            "v_0f_0_10", "v_0f_1_10", "v_0f_0_11", "v_0f_1_11", "v_0f_0_28", "v_0f_1_28", "v_0f_0_29", "v_0f_1_29",
            "v_0f_0_2b", "v_0f_1_2b",
            // One instruction of the host's each (R129).
            "v_0f_1_d5", "v_0f_1_d8", "v_0f_1_d9", "v_0f_1_dc", "v_0f_1_dd", "v_0f_1_e0", "v_0f_1_e3", "v_0f_1_e8", "v_0f_1_e9",
            "v_0f_1_ea", "v_0f_1_ec", "v_0f_1_ed", "v_0f_1_ee", "v_0f38_1_29", "v_0f38_1_37", "v_0f38_1_38", "v_0f38_1_39",
            "v_0f38_1_3a", "v_0f38_1_3b", "v_0f38_1_3c", "v_0f38_1_3d", "v_0f38_1_3e", "v_0f38_1_3f", "v_0f38_1_40",
            "v_0f38_1_1c", "v_0f38_1_1d", "v_0f38_1_1e", "v_0f_0_14", "v_0f_1_14", "v_0f_0_15", "v_0f_1_15",
            "v_0f_0_12", "v_0f_1_12", "v_0f_0_16", "v_0f_1_16", "v_0f_1_d7", "v_0f_0_c6",
        ];
        // Held by the check alone: the scalar floats and their kin (R126), whose
        // programs give them what is not a number, which a block leaves to the
        // interpreter; and the moves between an XMM and a general register, whose
        // rows have forms with W that are the interpreter's.
        const CHECKED: &[&str] = &[
            "v_0f_2_10", "v_0f_3_10", "v_0f_2_11", "v_0f_3_11", "v_0f_2_2a", "v_0f_3_2a", "v_0f_2_2c", "v_0f_3_2c",
            "v_0f_0_2e", "v_0f_1_2e", "v_0f_0_2f", "v_0f_1_2f", "v_0f_2_51", "v_0f_3_51",
            "v_0f_0_54", "v_0f_1_54", "v_0f_0_55", "v_0f_1_55", "v_0f_0_56", "v_0f_1_56", "v_0f_0_57", "v_0f_1_57",
            "v_0f_2_58", "v_0f_3_58", "v_0f_2_59", "v_0f_3_59", "v_0f_2_5a", "v_0f_3_5a", "v_0f_2_5c", "v_0f_3_5c",
            "v_0f_2_5d", "v_0f_3_5d", "v_0f_2_5e", "v_0f_3_5e", "v_0f_2_5f", "v_0f_3_5f",
            "v_0f_1_6e", "v_0f_1_7e", "v_0f_2_7e", "v_0f_1_d6",
        ];
        let rows = rows_again();
        for (name, in_blocks) in IN_BLOCKS.iter().map(|n| (*n, true)).chain(CHECKED.iter().map(|n| (*n, false))) {
            let row = rows.iter().find(|r| r.case() == name).ok_or(format!("no row for {name}"))?;
            let built = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("checked_{name}"));
            std::fs::write(&built, generator::program(row).ok_or("no program")?).map_err(|e| e.to_string())?;
            let out = Command::new(env!("CARGO_BIN_EXE_r64m")).args(["--jit-check", "--jit-now", "--jit-why"]).arg(&built).output().map_err(|e| e.to_string())?;
            let said = String::from_utf8_lossy(&out.stderr);
            if !out.status.success() {
                return Err(format!("{name}: {}: {}", out.status, said.lines().next().unwrap_or("")).into());
            }
            let hosts = name.starts_with("v_0f38_1_d") || name == "v_0f3a_1_44";
            if !in_blocks || hosts && !cfg!(target_arch = "aarch64") {
                continue;
            }
            // The row's own instruction as `--jit-why` names it: behind VEX at 128
            // bits (`c4`, the map, the prefix with no 10h for 256 bits, the opcode),
            // and in its legacy form (its prefix, 0Fh, the map's byte, the opcode).
            let mut parts = name.split('_').skip(1);
            let (map, pp, op) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            let behind_vex = format!("c4 {} 0{pp} {op}", match map { "0f" => "01", "0f38" => "02", _ => "03" });
            let prefix = match pp { "1" => "66 ", "2" => "f3 ", "3" => "f2 ", _ => "" };
            let legacy = format!("{prefix}0f {}{op}", match map { "0f" => "", "0f38" => "38 ", _ => "3a " });
            for line in said.lines().filter(|l| l.contains("why: ") && !l.contains("where no")) {
                let key = line.split_whitespace().skip(3).collect::<Vec<_>>().join(" ");
                if key == behind_vex || key.starts_with(&format!("{behind_vex} ")) || key == legacy || key.starts_with(&format!("{legacy} f")) {
                    return Err(format!("{name}: left to the interpreter: {line}").into());
                }
            }
        }
        Ok(())
    }));
    trials.push(Trial::test("--cpu=v1: VPXOR is no instruction to the translator either", || {
        let row = rows_again().into_iter().find(|r| r.case() == "v_0f_1_ef").ok_or("no row for PXOR")?;
        let built = Path::new(env!("CARGO_TARGET_TMPDIR")).join("v1_vpxor");
        std::fs::write(&built, generator::program(&row).ok_or("no program")?).map_err(|e| e.to_string())?;
        let out = Command::new(env!("CARGO_BIN_EXE_r64m")).args(["--cpu=v1", "--jit-now"]).arg(&built).output().map_err(|e| e.to_string())?;
        let said = String::from_utf8_lossy(&out.stderr);
        if out.status.success() || !said.contains("not an instruction of the CPU r64m is asked to be (--cpu=v1): C") {
            return Err(format!("{}: {said}", out.status).into());
        }
        Ok(())
    }));
    // Without `--cpu=haswell` a row that is a Haswell's is no instruction (R233),
    // and F3h before BSF is nothing.
    trials.push(Trial::test("without --cpu=haswell: ANDN is no instruction", || {
        let listed = Command::new(env!("CARGO_BIN_EXE_r64m")).args(["--cpu=haswell", "--rows"]).output().map_err(|e| e.to_string())?;
        let row = generator::rows(&String::from_utf8_lossy(&listed.stdout)).into_iter().find(|r| r.case() == "v_0f38_0_f2").ok_or("no row for ANDN")?;
        let built = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ivy_andn");
        std::fs::write(&built, generator::program(&row).ok_or("no program")?).map_err(|e| e.to_string())?;
        for way in ["--interpret", "--jit-now"] {
            let out = Command::new(env!("CARGO_BIN_EXE_r64m")).arg(way).arg(&built).output().map_err(|e| e.to_string())?;
            let said = String::from_utf8_lossy(&out.stderr);
            if out.status.success() || !said.contains("not an instruction: C4 E2 60 F2") {
                return Err(format!("{way}: {}: {said}", out.status).into());
            }
        }
        Ok(())
    }));
    // Nor is a form of 256 bits that AVX2 added to a row the Ivy Bridge has (R235):
    // VPADDQ of YMM registers.
    trials.push(Trial::test("without --cpu=haswell: VPADDQ of 256 bits is no instruction", || {
        let listed = Command::new(env!("CARGO_BIN_EXE_r64m")).args(["--cpu=haswell", "--rows"]).output().map_err(|e| e.to_string())?;
        let row = generator::rows(&String::from_utf8_lossy(&listed.stdout)).into_iter().find(|r| r.case() == "v_0f_1_d4").ok_or("no row for PADDQ")?;
        let built = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ivy_vpaddq");
        std::fs::write(&built, generator::program(&row).ok_or("no program")?).map_err(|e| e.to_string())?;
        for way in ["--interpret", "--jit-now"] {
            let out = Command::new(env!("CARGO_BIN_EXE_r64m")).arg(way).arg(&built).output().map_err(|e| e.to_string())?;
            let said = String::from_utf8_lossy(&out.stderr);
            if out.status.success() || !said.contains("not an instruction: C5 E5 D4") {
                return Err(format!("{way}: {}: {said}", out.status).into());
            }
        }
        Ok(())
    }));
    trials.push(Trial::test("--cpu=: no other name", || {
        let out = Command::new(env!("CARGO_BIN_EXE_r64m")).args(["--cpu=skylake", "/bin/true"]).output().map_err(|e| e.to_string())?;
        if out.status.success() || !String::from_utf8_lossy(&out.stderr).contains("whole") {
            return Err("another name was taken".into());
        }
        Ok(())
    }));
    libtest_mimic::run(&args, trials).exit();
}
