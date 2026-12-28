// SPDX-License-Identifier: BSD-3-Clause
use super::*;

#[test]
fn fixture_builds_valid_synthetic_image() {
    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    write_official_sidecars(&fixture);
    let opened = raven_image::open_image(&fixture.image).unwrap();
    assert!(opened.info.verification.deployable());
    assert_eq!(opened.info.gpt.partitions.len(), 2);
    assert_eq!(opened.info.fat.kind, "FAT12");
    assert!(opened.info.ufs_version.contains("UFS"));
}

#[test]
fn synthetic_elf_contains_requested_dependency() {
    let bytes = elf_bytes(183, &["libc.so.1", "libm.so.1"]);
    let analysis = raven_overlay::analyze_elf(&bytes).unwrap();
    assert_eq!(analysis.arch.machine, 183);
    assert_eq!(analysis.needed, ["libc.so.1", "libm.so.1"]);
}
