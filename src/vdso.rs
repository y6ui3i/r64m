//! The vDSO r64m gives a program (R168): an ELF image of x86-64 the kernel puts in
//! each process and names in the auxiliary vector (AT_SYSINFO_EHDR), whose
//! functions a C library calls in place of clock_gettime, gettimeofday, time and
//! getcpu. The kernel's reads the clock without entering the kernel; r64m's has the
//! same names, the same version and the same answers (held to hal's by the case
//! `vdso`), and each function is the call itself: MOV EAX, the call's number;
//! SYSCALL; RET.

use crate::mem::{Mem, MapError, PAGE, R, W, X};

/// Where it is put: two pages under the dynamic linker, in the room between the
/// highest place `mmap` gives and the linker, which nothing is given from.
pub const VDSO_AT: u64 = crate::elf::INTERP_AT - 2 * PAGE;

/// Puts the image at `VDSO_AT`, to be read and run, and gives back where it is.
pub fn put(mem: &mut Mem) -> Result<u64, MapError> {
    let image = image();
    mem.map(VDSO_AT, image.len() as u64, R | W)?;
    mem.write_bytes(VDSO_AT, &image).expect("the vDSO's page was just mapped");
    mem.protect(VDSO_AT, image.len() as u64, R | X)?;
    Ok(VDSO_AT)
}

/// The functions, each with the call it makes.
const FUNCTIONS: [(&str, u32); 5] = [
    ("__vdso_clock_gettime", 228),
    ("__vdso_clock_getres", 229),
    ("__vdso_gettimeofday", 96),
    ("__vdso_time", 201),
    ("__vdso_getcpu", 309),
];

/// The version the kernel's functions have.
const VERSION: &str = "LINUX_2.6";
/// The image's own name, its base version's.
const SONAME: &str = "linux-vdso.so.1";

/// The hash of a name as ELF's DT_HASH and version definitions have it.
fn elf_hash(name: &str) -> u32 {
    let mut h: u32 = 0;
    for &b in name.as_bytes() {
        h = (h << 4).wrapping_add(b as u32);
        let g = h & 0xf000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

/// The image, to be put at any address: one page, loaded at 0 of itself.
fn image() -> Vec<u8> {
    let mut b = vec![0u8; 4096];
    let put = |b: &mut Vec<u8>, at: usize, bytes: &[u8]| b[at..at + bytes.len()].copy_from_slice(bytes);
    let u16_ = |v: u16| v.to_le_bytes();
    let u32_ = |v: u32| v.to_le_bytes();
    let u64_ = |v: u64| v.to_le_bytes();

    // Where each part goes.
    const PHDRS: usize = 0x40;
    const HASH: usize = 0xb0;
    let n = FUNCTIONS.len() + 1; // symbol 0 is none
    let symtab = (HASH + 4 * (2 + 1 + n) + 7) & !7;
    let strtab = symtab + 24 * n;
    // The strings: the names, the version, the image's own name.
    let mut strings = vec![0u8];
    let mut name_at = Vec::new();
    for (name, _) in FUNCTIONS {
        name_at.push(strings.len() as u32);
        strings.extend_from_slice(name.as_bytes());
        strings.push(0);
    }
    let version_at = strings.len() as u32;
    strings.extend_from_slice(VERSION.as_bytes());
    strings.push(0);
    let soname_at = strings.len() as u32;
    strings.extend_from_slice(SONAME.as_bytes());
    strings.push(0);
    let versym = (strtab + strings.len() + 1) & !1;
    let verdef = (versym + 2 * n + 3) & !3;
    let dynamic = (verdef + 2 * (20 + 8) + 7) & !7;
    let dyn_entries: [(u64, u64); 10] = [
        (4, HASH as u64),            // DT_HASH
        (5, strtab as u64),          // DT_STRTAB
        (6, symtab as u64),          // DT_SYMTAB
        (10, strings.len() as u64),  // DT_STRSZ
        (11, 24),                    // DT_SYMENT
        (14, soname_at as u64),      // DT_SONAME
        (0x6fff_fff0, versym as u64), // DT_VERSYM
        (0x6fff_fffc, verdef as u64), // DT_VERDEF
        (0x6fff_fffd, 2),            // DT_VERDEFNUM
        (0, 0),                      // DT_NULL
    ];
    let text = (dynamic + 16 * dyn_entries.len() + 15) & !15;
    assert!(text + 16 * FUNCTIONS.len() <= b.len());

    // The ELF header.
    put(&mut b, 0, b"\x7fELF\x02\x01\x01\x00");
    put(&mut b, 16, &u16_(3)); // ET_DYN
    put(&mut b, 18, &u16_(62)); // EM_X86_64
    put(&mut b, 20, &u32_(1));
    put(&mut b, 24, &u64_(0)); // no entry
    put(&mut b, 32, &u64_(PHDRS as u64));
    put(&mut b, 40, &u64_(0)); // no sections
    put(&mut b, 52, &u16_(64));
    put(&mut b, 54, &u16_(56));
    put(&mut b, 56, &u16_(2));
    put(&mut b, 58, &u16_(64));
    // PT_LOAD of the whole page, to be read and run; PT_DYNAMIC.
    let phdr = |b: &mut Vec<u8>, at: usize, kind: u32, flags: u32, off: u64, size: u64, align: u64| {
        put(b, at, &u32_(kind));
        put(b, at + 4, &u32_(flags));
        for (i, v) in [off, off, off, size, size, align].into_iter().enumerate() {
            put(b, at + 8 + 8 * i, &u64_(v));
        }
    };
    phdr(&mut b, PHDRS, 1, 5, 0, 4096, 4096);
    phdr(&mut b, PHDRS + 56, 2, 4, dynamic as u64, 16 * dyn_entries.len() as u64, 8);
    // DT_HASH: one bucket, every symbol on its chain.
    put(&mut b, HASH, &u32_(1));
    put(&mut b, HASH + 4, &u32_(n as u32));
    put(&mut b, HASH + 8, &u32_(1));
    for i in 0..n {
        let next = if i == 0 || i + 1 == n { 0 } else { i as u32 + 1 };
        put(&mut b, HASH + 12 + 4 * i, &u32_(next));
    }
    // The symbols: functions, global, in a section that is not none.
    for (i, _) in FUNCTIONS.iter().enumerate() {
        let at = symtab + 24 * (i + 1);
        put(&mut b, at, &u32_(name_at[i]));
        b[at + 4] = 0x12; // STB_GLOBAL, STT_FUNC
        put(&mut b, at + 6, &u16_(1));
        put(&mut b, at + 8, &u64_((text + 16 * i) as u64));
        put(&mut b, at + 16, &u64_(8));
    }
    put(&mut b, strtab, &strings);
    // The versions: symbol 0 local, the functions LINUX_2.6 (index 2).
    for i in 1..n {
        put(&mut b, versym + 2 * i, &u16_(2));
    }
    // The definitions: the base (the image's name), then LINUX_2.6.
    for (k, (flags, index, name, at_name)) in [(1u16, 1u16, SONAME, soname_at), (0, 2, VERSION, version_at)].into_iter().enumerate() {
        let at = verdef + 28 * k;
        put(&mut b, at, &u16_(1)); // vd_version
        put(&mut b, at + 2, &u16_(flags));
        put(&mut b, at + 4, &u16_(index));
        put(&mut b, at + 6, &u16_(1)); // vd_cnt
        put(&mut b, at + 8, &u32_(elf_hash(name)));
        put(&mut b, at + 12, &u32_(20)); // vd_aux
        put(&mut b, at + 16, &u32_(if k == 0 { 28 } else { 0 })); // vd_next
        put(&mut b, at + 20, &u32_(at_name));
        put(&mut b, at + 24, &u32_(0));
    }
    for (i, (tag, value)) in dyn_entries.into_iter().enumerate() {
        put(&mut b, dynamic + 16 * i, &u64_(tag));
        put(&mut b, dynamic + 16 * i + 8, &u64_(value));
    }
    // Each function: MOV EAX, the call; SYSCALL; RET.
    for (i, (_, call)) in FUNCTIONS.iter().enumerate() {
        let at = text + 16 * i;
        b[at] = 0xb8;
        put(&mut b, at + 1, &u32_(*call));
        put(&mut b, at + 5, &[0x0f, 0x05, 0xc3]);
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_hashes_as_glibc_looks_for_it() {
        // glibc's dl-vdso looks for LINUX_2.6 by this hash.
        assert_eq!(elf_hash(VERSION), 0x3ae75f6);
    }

    #[test]
    fn each_function_is_found_by_the_hash_table() {
        let b = image();
        let word = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
        let long = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) as usize;
        // The dynamic section, from the second program header.
        let dynamic = long(0x40 + 56 + 8);
        let mut tags = std::collections::HashMap::new();
        for i in 0.. {
            let (tag, value) = (long(dynamic + 16 * i), long(dynamic + 16 * i + 8));
            if tag == 0 {
                break;
            }
            tags.insert(tag, value);
        }
        let (hash, symtab, strtab) = (tags[&4], tags[&6], tags[&5]);
        for (name, call) in FUNCTIONS {
            let mut i = word(hash + 8 + 4 * (elf_hash(name) as usize % word(hash)));
            let found = loop {
                assert_ne!(i, 0, "{name} is not on its chain");
                let at = symtab + 24 * i;
                let named = &b[strtab + word(at)..];
                if &named[..name.len() + 1] == format!("{name}\0").as_bytes() {
                    break long(at + 8);
                }
                i = word(hash + 8 + 4 * word(hash) + 4 * i);
            };
            assert_eq!(b[found], 0xb8);
            assert_eq!(word(found + 1) as u32, call);
            assert_eq!(&b[found + 5..found + 8], &[0x0f, 0x05, 0xc3]);
        }
    }
}
