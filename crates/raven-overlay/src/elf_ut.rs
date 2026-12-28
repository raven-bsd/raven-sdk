// SPDX-License-Identifier: BSD-3-Clause
use super::*;

fn minimal_elf(machine: u16) -> Vec<u8> {
    let mut bytes = vec![0u8; 8192];
    bytes[..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2;
    bytes[5] = 1;
    bytes[6] = 1;
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
    bytes[18..20].copy_from_slice(&machine.to_le_bytes());
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
    // ELF64 header
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    bytes[56..58].copy_from_slice(&3u16.to_le_bytes()); // e_phnum
    // PT_INTERP at 0x200
    let interp = b"/lib/ld.so\0";
    bytes[0x200..0x200 + interp.len()].copy_from_slice(interp);
    // PT_LOAD covering 0x1000 -> file offset 0x1000
    let load = 64;
    bytes[load..load + 4].copy_from_slice(&1u32.to_le_bytes());
    bytes[load + 8..load + 16].copy_from_slice(&0x1000u64.to_le_bytes());
    bytes[load + 16..load + 24].copy_from_slice(&0x1000u64.to_le_bytes());
    bytes[load + 32..load + 40].copy_from_slice(&0x1000u64.to_le_bytes());
    // PT_DYNAMIC at file offset 0x300
    let dynamic_ph = load + 56;
    bytes[dynamic_ph..dynamic_ph + 4].copy_from_slice(&2u32.to_le_bytes());
    bytes[dynamic_ph + 8..dynamic_ph + 16].copy_from_slice(&0x300u64.to_le_bytes());
    bytes[dynamic_ph + 32..dynamic_ph + 40].copy_from_slice(&80u64.to_le_bytes());
    // PT_INTERP header
    let interp_ph = dynamic_ph + 56;
    bytes[interp_ph..interp_ph + 4].copy_from_slice(&3u32.to_le_bytes());
    bytes[interp_ph + 8..interp_ph + 16].copy_from_slice(&0x200u64.to_le_bytes());
    bytes[interp_ph + 32..interp_ph + 40].copy_from_slice(&(interp.len() as u64).to_le_bytes());
    // Dynamic entries: DT_NEEDED -> offset 1 in strtab, DT_STRTAB -> vaddr 0x1000, DT_STRSZ
    let dyn_entries = [
        (1i64, 1u64),
        (1i64, 11u64),
        (5i64, 0x1000u64),
        (10i64, 64u64),
        (0i64, 0u64),
    ];
    for (index, (tag, value)) in dyn_entries.iter().enumerate() {
        let offset = 0x300 + index * 16;
        bytes[offset..offset + 8].copy_from_slice(&tag.to_le_bytes());
        bytes[offset + 8..offset + 16].copy_from_slice(&value.to_le_bytes());
    }
    let strtab = b"\0libc.so.1\0libm.so.1\0";
    bytes[0x1000..0x1000 + strtab.len()].copy_from_slice(strtab);
    bytes
}

#[test]
fn parses_arch_interpreter_and_needed_libraries() {
    let analysis = analyze_elf(&minimal_elf(183)).unwrap();
    assert_eq!(analysis.arch.machine, 183);
    assert_eq!(analysis.interpreter.as_deref(), Some("/lib/ld.so"));
    assert_eq!(analysis.needed, ["libc.so.1", "libm.so.1"]);
    assert!(analysis.arch.label().contains("aarch64"));
    assert!(analysis.warning.is_none());
}

#[test]
fn derives_machine_without_hardcoding_platform() {
    assert_eq!(parse_arch(&minimal_elf(62)).unwrap().machine, 62);
    assert_ne!(
        parse_arch(&minimal_elf(62)).unwrap(),
        parse_arch(&minimal_elf(183)).unwrap()
    );
}

#[test]
fn rejects_non_elf_and_truncated_headers() {
    assert!(parse_arch(b"#!/usr/bin/sh\n").is_err());
    assert!(parse_arch(b"\x7fELF").is_err());
    let mut bad = minimal_elf(183);
    bad[4] = 9;
    assert!(parse_arch(&bad).is_err());
    let mut bad = minimal_elf(183);
    bad[32..40].copy_from_slice(&0xffff_ffff_ffff_fff0u64.to_le_bytes());
    assert!(analyze_elf(&bad).is_err());
}
