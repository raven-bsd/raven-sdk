// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Synthetic GPT + FAT + UFS fixture builder shared by SDK integration and
//! TUI tests. It creates small regular images without touching real devices.

#![deny(unsafe_code)]

use raven_proto_block::gpt::crc32;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use ufs_mkfs::MkfsOptions;

/// Partition geometry shared by fixtures and release sidecar helpers.
pub const BOOT_START_LBA: u64 = 2048;
/// Boot partition sector count (1 MiB).
pub const BOOT_SECTORS: u64 = 2048;
/// Root partition first LBA.
pub const ROOT_START_LBA: u64 = 4096;

const BOOT_TYPE: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];
const ROOT_TYPE: [u8; 16] = [
    0xb6, 0x7c, 0x6e, 0x51, 0xcf, 0x6e, 0xd6, 0x11, 0x8f, 0xf8, 0, 2, 0x2d, 9, 0x71, 0x2b,
];

/// Built synthetic image and its temporary workspace.
pub struct Fixture {
    /// Temporary directory; dropped with the fixture.
    pub _dir: TempDir,
    /// Path to the complete image.
    pub image: PathBuf,
    /// Root filesystem length in bytes.
    pub root_bytes: u64,
    /// Host tree populated into the UFS root.
    pub host_tree: PathBuf,
}

/// Write a minimal valid FAT boot sector for the small fixture boot partition.
pub fn write_fat_boot(sector: &mut [u8]) {
    sector.fill(0);
    sector[0] = 0xeb;
    sector[1] = 0x3c;
    sector[2] = 0x90;
    sector[11..13].copy_from_slice(&512u16.to_le_bytes());
    sector[13] = 1;
    sector[14..16].copy_from_slice(&1u16.to_le_bytes());
    sector[16] = 2;
    sector[17..19].copy_from_slice(&512u16.to_le_bytes());
    sector[19..21].copy_from_slice(&(BOOT_SECTORS as u16).to_le_bytes());
    sector[21] = 0xf8;
    sector[22..24].copy_from_slice(&6u16.to_le_bytes());
    sector[43..54].copy_from_slice(b"RAVENESP   ");
    sector[510..512].copy_from_slice(&[0x55, 0xaa]);
}

/// Build a tiny ELF header (with an optional dynamic `DT_NEEDED` list).
///
/// The file is structurally valid for header and dynamic-section parsing but
/// is not intended to execute.
pub fn elf_bytes(machine: u16, needed: &[&str]) -> Vec<u8> {
    let mut bytes = vec![0u8; 4096];
    bytes[..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2;
    bytes[5] = 1;
    bytes[6] = 1;
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
    bytes[18..20].copy_from_slice(&machine.to_le_bytes());
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
    if needed.is_empty() {
        return bytes;
    }
    let strtab_offset = 0x800usize;
    let dynamic_offset = 0x300usize;
    let mut strtab = vec![0u8];
    let mut offsets = Vec::new();
    for name in needed {
        offsets.push(strtab.len() as u64);
        strtab.extend_from_slice(name.as_bytes());
        strtab.push(0);
    }
    bytes[strtab_offset..strtab_offset + strtab.len()].copy_from_slice(&strtab);
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
    bytes[56..58].copy_from_slice(&2u16.to_le_bytes());
    // PT_LOAD mapping virtual address 0x800 -> file offset 0x800.
    let load = 64usize;
    bytes[load..load + 4].copy_from_slice(&1u32.to_le_bytes());
    bytes[load + 8..load + 16].copy_from_slice(&(strtab_offset as u64).to_le_bytes());
    bytes[load + 16..load + 24].copy_from_slice(&(strtab_offset as u64).to_le_bytes());
    bytes[load + 32..load + 40].copy_from_slice(&0x800u64.to_le_bytes());
    // PT_DYNAMIC at 0x300.
    let dynamic_ph = load + 56;
    let dynamic_bytes = (needed.len() as u64 + 4) * 16;
    bytes[dynamic_ph..dynamic_ph + 4].copy_from_slice(&2u32.to_le_bytes());
    bytes[dynamic_ph + 8..dynamic_ph + 16].copy_from_slice(&(dynamic_offset as u64).to_le_bytes());
    bytes[dynamic_ph + 32..dynamic_ph + 40].copy_from_slice(&dynamic_bytes.to_le_bytes());
    let mut entries: Vec<(i64, u64)> = offsets.iter().map(|offset| (1i64, *offset)).collect();
    entries.push((5, strtab_offset as u64));
    entries.push((10, strtab.len() as u64));
    entries.push((0, 0));
    for (index, (tag, value)) in entries.iter().enumerate() {
        let offset = dynamic_offset + index * 16;
        bytes[offset..offset + 8].copy_from_slice(&tag.to_le_bytes());
        bytes[offset + 8..offset + 16].copy_from_slice(&value.to_le_bytes());
    }
    let _ = dynamic_bytes;
    bytes
}

/// Populate a host tree with an ELF `/usr/bin/sh` of the requested machine.
pub fn default_host_tree(host: &Path, machine: u16) {
    let bin = host.join("usr/bin");
    fs::create_dir_all(&bin).unwrap();
    let sh = bin.join("sh");
    fs::write(&sh, elf_bytes(machine, &[])).unwrap();
    fs::set_permissions(&sh, fs::Permissions::from_mode(0o755)).unwrap();
    let etc = host.join("etc");
    fs::create_dir_all(&etc).unwrap();
    fs::write(
        etc.join("os-release"),
        "NAME=\"RavenBSD\"\nID=ravenbsd\nVERSION_ID=\"0.1.0\"\n",
    )
    .unwrap();
}

/// Build a synthetic GPT image with a FAT32 boot partition and UFS2 root.
pub fn build_image(root_bytes: u64, machine: u16, populate: impl FnOnce(&Path)) -> Fixture {
    assert_eq!(root_bytes % 512, 0);
    let dir = tempfile::tempdir().unwrap();
    let host_tree = dir.path().join("host");
    default_host_tree(&host_tree, machine);
    populate(&host_tree);
    let root_file = dir.path().join("root.ufs");
    ufs_mkfs::format_image(
        &root_file,
        &MkfsOptions {
            size: root_bytes,
            version: 2,
            block_size: 4096,
            fragment_size: 512,
            bytes_per_inode: 4096,
            minfree: 5,
            label: "",
            timestamp: 0,
        },
        Some(&host_tree),
    )
    .expect("format UFS fixture");
    let root_sectors = root_bytes / 512;
    let total_sectors = ROOT_START_LBA + root_sectors + 34;
    let image = dir.path().join("ravenbsd-test.img");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&image)
        .unwrap();
    file.set_len(total_sectors * 512).unwrap();
    let mut boot = [0u8; 512];
    write_fat_boot(&mut boot);
    file.seek(SeekFrom::Start(BOOT_START_LBA * 512)).unwrap();
    file.write_all(&boot).unwrap();
    // Copy the formatted root filesystem into its partition.
    let mut root = File::open(&root_file).unwrap();
    file.seek(SeekFrom::Start(ROOT_START_LBA * 512)).unwrap();
    std::io::copy(&mut root, &mut file).unwrap();
    write_gpt(&mut file, total_sectors, ROOT_START_LBA, root_sectors);
    file.sync_all().unwrap();
    // Keep the host tree out of the image path; remove the intermediate file.
    fs::remove_file(&root_file).ok();
    Fixture {
        _dir: dir,
        image,
        root_bytes,
        host_tree,
    }
}

fn write_entry(
    entry: &mut [u8],
    type_guid: &[u8; 16],
    unique: u8,
    name: &str,
    start: u64,
    last: u64,
) {
    entry.fill(0);
    entry[..16].copy_from_slice(type_guid);
    let mut guid = [0u8; 16];
    guid[0] = unique;
    guid[15] = 0x5a;
    entry[16..32].copy_from_slice(&guid);
    entry[32..40].copy_from_slice(&start.to_le_bytes());
    entry[40..48].copy_from_slice(&last.to_le_bytes());
    for (index, unit) in name.encode_utf16().take(36).enumerate() {
        let offset = 56 + index * 2;
        entry[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
    }
}

fn write_gpt(file: &mut File, total_sectors: u64, root_start: u64, root_sectors: u64) {
    let mut mbr = [0u8; 512];
    mbr[446] = 0;
    mbr[450] = 0xee;
    mbr[454..458].copy_from_slice(&1u32.to_le_bytes());
    mbr[458..462].copy_from_slice(&u32::try_from(total_sectors - 1).unwrap().to_le_bytes());
    mbr[510..512].copy_from_slice(&[0x55, 0xaa]);
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&mbr).unwrap();

    let mut entries = vec![0u8; 128 * 128];
    write_entry(
        &mut entries[..128],
        &BOOT_TYPE,
        1,
        "BOOT",
        BOOT_START_LBA,
        BOOT_START_LBA + BOOT_SECTORS - 1,
    );
    write_entry(
        &mut entries[128..256],
        &ROOT_TYPE,
        2,
        "ROOT",
        root_start,
        root_start + root_sectors - 1,
    );
    let entries_crc = crc32(&entries);
    let backup_entries_lba = total_sectors - 33;
    file.seek(SeekFrom::Start(2 * 512)).unwrap();
    file.write_all(&entries).unwrap();
    file.seek(SeekFrom::Start(backup_entries_lba * 512))
        .unwrap();
    file.write_all(&entries).unwrap();

    let write_header = |file: &mut File, current: u64, backup: u64, entries_lba: u64| {
        let mut header = [0u8; 512];
        header[..8].copy_from_slice(b"EFI PART");
        header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&current.to_le_bytes());
        header[32..40].copy_from_slice(&backup.to_le_bytes());
        header[40..48].copy_from_slice(&34u64.to_le_bytes());
        header[48..56].copy_from_slice(&(total_sectors - 34).to_le_bytes());
        let mut disk_guid = [0u8; 16];
        disk_guid[..4].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        disk_guid[15] = 0x77;
        header[56..72].copy_from_slice(&disk_guid);
        header[72..80].copy_from_slice(&entries_lba.to_le_bytes());
        header[80..84].copy_from_slice(&128u32.to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        header[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crc32(&header[..92]);
        header[16..20].copy_from_slice(&crc.to_le_bytes());
        file.seek(SeekFrom::Start(current * 512)).unwrap();
        file.write_all(&header).unwrap();
    };
    write_header(file, 1, total_sectors - 1, 2);
    write_header(file, total_sectors - 1, 1, backup_entries_lba);
}

/// Compute SHA-256 of a file.
pub fn sha256_file(path: &Path) -> String {
    let mut file = File::open(path).unwrap();
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 512 * 1024];
    loop {
        let read = file.read(&mut buffer).unwrap();
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    format!("{:x}", hasher.finalize())
}

/// Write official-style release sidecars for a fixture image.
pub fn write_official_sidecars(fixture: &Fixture) -> String {
    let sha = sha256_file(&fixture.image);
    let size = fs::metadata(&fixture.image).unwrap().len();
    let root_sectors = fixture.root_bytes / 512;
    let name = fixture.image.file_name().unwrap().to_str().unwrap();
    fs::write(
        fixture.image.with_file_name(format!("{name}.sha256")),
        format!("{sha}  {name}\n"),
    )
    .unwrap();
    let manifest = serde_json::json!({
        "verification": "passed",
        "dirty": false,
        "version": "0.1.0",
        "profile": "test-profile",
        "platform": "test-platform",
        "architecture": "test-architecture",
        "kernel_revision": "abc1234",
        "revision": "0123456789abcdef",
        "sha256": sha,
        "size": size,
        "partitions": [
            {"index": 1, "name": "BOOT", "start_lba": BOOT_START_LBA, "sectors": BOOT_SECTORS},
            {"index": 2, "name": "ROOT", "start_lba": ROOT_START_LBA, "sectors": root_sectors}
        ]
    });
    fs::write(
        fixture.image.with_extension("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    sha
}

/// Create a regular overlay directory with optional executable mode handling.
pub fn write_overlay_file(root: &Path, relative: &str, content: &[u8], mode: u32) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Copy a file with a fresh name in a directory.
pub fn copy_image(source: &Path, destination: &Path) {
    fs::copy(source, destination).unwrap();
}

#[cfg(test)]
#[path = "lib_ut.rs"]
mod tests;
