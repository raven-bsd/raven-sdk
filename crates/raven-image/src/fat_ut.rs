// SPDX-License-Identifier: BSD-3-Clause
use super::*;

fn fat32() -> Vec<u8> {
    let mut sector = vec![0u8; 512];
    sector[0] = 0xeb;
    sector[1] = 0x58;
    sector[2] = 0x90;
    sector[11..13].copy_from_slice(&512u16.to_le_bytes());
    sector[13] = 8;
    sector[14..16].copy_from_slice(&32u16.to_le_bytes());
    sector[16] = 2;
    sector[21] = 0xf8;
    sector[32..36].copy_from_slice(&1_000_000u32.to_le_bytes());
    sector[36..40].copy_from_slice(&1000u32.to_le_bytes());
    sector[71..82].copy_from_slice(b"RAVENBOOT  ");
    sector[82..90].copy_from_slice(b"FAT32   ");
    sector[510..512].copy_from_slice(&[0x55, 0xaa]);
    sector
}

#[test]
fn recognizes_fat32_and_rejects_bad_signatures() {
    let info = parse_boot_sector(&fat32()).unwrap();
    assert_eq!(info.kind, "FAT32");
    assert_eq!(info.label.as_deref(), Some("RAVENBOOT"));
    assert_eq!(info.bytes_per_sector, 512);

    let mut bad = fat32();
    bad[510] = 0;
    assert!(parse_boot_sector(&bad).is_err());

    let mut bad = fat32();
    bad[82..90].copy_from_slice(b"FAT16   ");
    assert!(parse_boot_sector(&bad).is_err());

    let mut bad = fat32();
    bad[13] = 3;
    assert!(parse_boot_sector(&bad).is_err());

    assert!(parse_boot_sector(&[0u8; 100]).is_err());
}
