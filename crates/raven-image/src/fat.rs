// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Minimal FAT boot-sector validation for the Pi boot partition.

/// Validated summary of a FAT boot partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FatInfo {
    /// FAT12, FAT16 or FAT32.
    pub kind: String,
    /// Volume label from the boot sector, if printable.
    pub label: Option<String>,
    /// Logical sector size in bytes.
    pub bytes_per_sector: u32,
    /// Sectors per allocation cluster.
    pub sectors_per_cluster: u32,
    /// Total sectors declared by the BPB.
    pub total_sectors: u32,
}

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn label(bytes: &[u8], offset: usize) -> Option<String> {
    let raw = bytes.get(offset..offset + 11)?;
    let text = String::from_utf8_lossy(raw);
    let trimmed = text.trim().trim_matches('\u{0}').trim();
    if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Parse and validate a 512-byte FAT boot sector.
///
/// The checks mirror the structural FAT rules needed to distinguish a genuine
/// boot filesystem from random partition contents. It never guesses.
pub fn parse_boot_sector(sector: &[u8]) -> Result<FatInfo, String> {
    if sector.len() < 512 {
        return Err("FAT boot sector is shorter than 512 bytes".into());
    }
    if sector[510..512] != [0x55, 0xaa] {
        return Err("FAT boot sector signature missing".into());
    }
    if sector[0] != 0xeb && sector[0] != 0xe9 {
        return Err("FAT jump instruction missing".into());
    }
    let bytes_per_sector = u32::from(le16(sector, 11));
    if !(512..=4096).contains(&bytes_per_sector) || !bytes_per_sector.is_power_of_two() {
        return Err("invalid FAT bytes-per-sector".into());
    }
    let sectors_per_cluster = u32::from(sector[13]);
    if sectors_per_cluster == 0
        || sectors_per_cluster > 128
        || !sectors_per_cluster.is_power_of_two()
    {
        return Err("invalid FAT sectors-per-cluster".into());
    }
    let reserved = u32::from(le16(sector, 14));
    let fats = u32::from(sector[16]);
    if reserved == 0 || !(1..=4).contains(&fats) {
        return Err("invalid FAT reserved or FAT count".into());
    }
    let root_entries = u32::from(le16(sector, 17));
    let total16 = u32::from(le16(sector, 19));
    let fat16 = u32::from(le16(sector, 22));
    let total32 = le32(sector, 32);
    let fat32 = le32(sector, 36);
    let total = if total16 != 0 { total16 } else { total32 };
    let fat_sectors = if fat16 != 0 { fat16 } else { fat32 };
    if total == 0 || fat_sectors == 0 {
        return Err("FAT geometry is zero".into());
    }
    let root_dir_sectors = (root_entries * 32).div_ceil(bytes_per_sector);
    let data_sectors = total
        .checked_sub(reserved + fats * fat_sectors + root_dir_sectors)
        .ok_or_else(|| "FAT geometry overflows".to_string())?;
    let clusters = data_sectors / sectors_per_cluster;
    let (kind, label_offset) = if clusters < 4085 {
        ("FAT12", 43)
    } else if clusters < 65_525 {
        ("FAT16", 43)
    } else {
        ("FAT32", 71)
    };
    if kind == "FAT32" {
        if fat16 != 0 || root_entries != 0 {
            return Err("invalid FAT32 BPB fields".into());
        }
        if sector.get(82..90) != Some(b"FAT32   ") {
            return Err("FAT32 filesystem type missing".into());
        }
    }
    Ok(FatInfo {
        kind: kind.to_owned(),
        label: label(sector, label_offset),
        bytes_per_sector,
        sectors_per_cluster,
        total_sectors: total,
    })
}

#[cfg(test)]
#[path = "fat_ut.rs"]
mod tests;
