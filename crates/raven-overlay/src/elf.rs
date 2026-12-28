// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Minimal bounds-checked ELF header and dynamic dependency reader.

use std::fmt;

/// ELF identity fields used to compare an overlay binary with the target image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElfArch {
    /// ELF class: 1 = 32-bit, 2 = 64-bit.
    pub class: u8,
    /// ELF data encoding: 1 = little-endian, 2 = big-endian.
    pub data: u8,
    /// ELF machine number (`e_machine`).
    pub machine: u16,
}

impl ElfArch {
    /// Human-readable architecture label.
    pub fn label(self) -> String {
        let machine = match self.machine {
            3 => "i386",
            8 => "mips",
            20 => "powerpc",
            21 => "powerpc64",
            40 => "arm",
            62 => "x86_64",
            183 => "aarch64",
            243 => "riscv",
            258 => "loongarch",
            other => return format!("machine-{other}"),
        };
        let class = match self.class {
            1 => "32-bit",
            2 => "64-bit",
            _ => "unknown-class",
        };
        let endian = match self.data {
            1 => "little-endian",
            2 => "big-endian",
            _ => "unknown-endian",
        };
        format!("{machine} ({class}, {endian})")
    }
}

impl fmt::Display for ElfArch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.label())
    }
}

/// Result of inspecting an ELF file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ElfAnalysis {
    /// Parsed architecture.
    pub arch: ElfArch,
    /// `DT_NEEDED` library names.
    pub needed: Vec<String>,
    /// `PT_INTERP` interpreter path.
    pub interpreter: Option<String>,
    /// Non-fatal dynamic-section parsing note.
    pub warning: Option<String>,
}

/// Whether a byte buffer begins with the ELF magic.
pub fn is_elf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x7fELF")
}

fn u16_at(bytes: &[u8], offset: usize, data: u8) -> Result<u16, String> {
    let raw: [u8; 2] = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| "ELF truncated".to_string())?
        .try_into()
        .map_err(|_| "ELF truncated".to_string())?;
    Ok(if data == 2 {
        u16::from_be_bytes(raw)
    } else {
        u16::from_le_bytes(raw)
    })
}

fn u32_at(bytes: &[u8], offset: usize, data: u8) -> Result<u32, String> {
    let raw: [u8; 4] = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| "ELF truncated".to_string())?
        .try_into()
        .map_err(|_| "ELF truncated".to_string())?;
    Ok(if data == 2 {
        u32::from_be_bytes(raw)
    } else {
        u32::from_le_bytes(raw)
    })
}

fn u64_at(bytes: &[u8], offset: usize, data: u8) -> Result<u64, String> {
    let raw: [u8; 8] = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| "ELF truncated".to_string())?
        .try_into()
        .map_err(|_| "ELF truncated".to_string())?;
    Ok(if data == 2 {
        u64::from_be_bytes(raw)
    } else {
        u64::from_le_bytes(raw)
    })
}

fn c_string(bytes: &[u8], offset: usize, limit: usize) -> Option<String> {
    let end_limit = offset.checked_add(limit)?.min(bytes.len());
    let slice = bytes.get(offset..end_limit)?;
    let end = slice.iter().position(|byte| *byte == 0)?;
    String::from_utf8(slice[..end].to_vec()).ok()
}

/// Parse only the ELF identity fields (requires at least 20 bytes).
pub fn parse_arch(bytes: &[u8]) -> Result<ElfArch, String> {
    if !is_elf(bytes) {
        return Err("not an ELF file".into());
    }
    if bytes.len() < 20 {
        return Err("ELF header is truncated".into());
    }
    let class = bytes[4];
    let data = bytes[5];
    if !matches!(class, 1 | 2) {
        return Err("unknown ELF class".into());
    }
    if !matches!(data, 1 | 2) {
        return Err("unknown ELF data encoding".into());
    }
    let machine = u16_at(bytes, 18, data)?;
    if machine == 0 {
        return Err("ELF machine is zero".into());
    }
    Ok(ElfArch {
        class,
        data,
        machine,
    })
}

#[derive(Clone, Copy)]
struct Load {
    vaddr: u64,
    offset: u64,
    filesz: u64,
}

fn vaddr_to_offset(loads: &[Load], address: u64) -> Option<u64> {
    loads.iter().find_map(|load| {
        let end = load.vaddr.checked_add(load.filesz)?;
        if address >= load.vaddr && address < end {
            load.offset.checked_add(address - load.vaddr)
        } else {
            None
        }
    })
}

/// Parse header, interpreter and dynamic `DT_NEEDED` entries.
///
/// Structural header errors are returned as `Err`; dynamic-section problems
/// that do not invalidate the executable identity are reported in `warning`.
pub fn analyze_elf(bytes: &[u8]) -> Result<ElfAnalysis, String> {
    let arch = parse_arch(bytes)?;
    let data = arch.data;
    let is64 = arch.class == 2;
    let minimum = if is64 { 64 } else { 52 };
    if bytes.len() < minimum {
        return Err("ELF header is truncated".into());
    }
    let phoff = if is64 {
        u64_at(bytes, 32, data)?
    } else {
        u64::from(u32_at(bytes, 28, data)?)
    };
    let phentsize = usize::from(u16_at(bytes, if is64 { 54 } else { 42 }, data)?);
    let phnum = usize::from(u16_at(bytes, if is64 { 56 } else { 44 }, data)?);
    let expected = if is64 { 56 } else { 32 };
    let mut analysis = ElfAnalysis {
        arch,
        ..ElfAnalysis::default()
    };
    if phnum == 0 || phentsize < expected {
        analysis.warning = Some("ELF has no usable program headers".into());
        return Ok(analysis);
    }
    let table_end = usize::try_from(phoff)
        .ok()
        .and_then(|start| start.checked_add(phnum.checked_mul(phentsize)?))
        .ok_or_else(|| "ELF program header table overflows".to_string())?;
    if table_end > bytes.len() {
        return Err("ELF program header table is truncated".into());
    }
    let mut loads = Vec::new();
    let mut dynamic: Option<(u64, u64)> = None;
    for index in 0..phnum {
        let offset = usize::try_from(phoff).unwrap_or(0) + index * phentsize;
        let p_type = u32_at(bytes, offset, data)?;
        match (is64, p_type) {
            (true, 1) => loads.push(Load {
                vaddr: u64_at(bytes, offset + 16, data)?,
                offset: u64_at(bytes, offset + 8, data)?,
                filesz: u64_at(bytes, offset + 32, data)?,
            }),
            (false, 1) => loads.push(Load {
                vaddr: u64::from(u32_at(bytes, offset + 8, data)?),
                offset: u64::from(u32_at(bytes, offset + 4, data)?),
                filesz: u64::from(u32_at(bytes, offset + 16, data)?),
            }),
            (true, 2) => {
                dynamic = Some((
                    u64_at(bytes, offset + 8, data)?,
                    u64_at(bytes, offset + 32, data)?,
                ))
            }
            (false, 2) => {
                dynamic = Some((
                    u64::from(u32_at(bytes, offset + 4, data)?),
                    u64::from(u32_at(bytes, offset + 16, data)?),
                ))
            }
            (_, 3) => {
                let (off, size) = if is64 {
                    (
                        u64_at(bytes, offset + 8, data)?,
                        u64_at(bytes, offset + 32, data)?,
                    )
                } else {
                    (
                        u64::from(u32_at(bytes, offset + 4, data)?),
                        u64::from(u32_at(bytes, offset + 16, data)?),
                    )
                };
                if let (Ok(start), Ok(length)) = (usize::try_from(off), usize::try_from(size))
                    && let Some(path) = c_string(bytes, start, length)
                {
                    analysis.interpreter = Some(path);
                }
            }
            _ => {}
        }
    }
    let Some((dyn_offset, dyn_size)) = dynamic else {
        return Ok(analysis);
    };
    let entry_size = if is64 { 16usize } else { 8usize };
    let start = match usize::try_from(dyn_offset) {
        Ok(value) => value,
        Err(_) => {
            analysis.warning = Some("ELF dynamic offset is out of range".into());
            return Ok(analysis);
        }
    };
    let size = usize::try_from(dyn_size).unwrap_or(0);
    let Some(end) = start.checked_add(size.min(bytes.len().saturating_sub(start))) else {
        analysis.warning = Some("ELF dynamic section overflows".into());
        return Ok(analysis);
    };
    let mut needed_offsets = Vec::new();
    let mut strtab = None;
    let mut strsz = None;
    let mut cursor = start;
    while cursor + entry_size <= end {
        let (tag, value) = if is64 {
            (
                u64_at(bytes, cursor, data)?,
                u64_at(bytes, cursor + 8, data)?,
            )
        } else {
            (
                u64::from(u32_at(bytes, cursor, data)?),
                u64::from(u32_at(bytes, cursor + 4, data)?),
            )
        };
        cursor += entry_size;
        match tag {
            0 => break,
            1 => needed_offsets.push(value),
            5 => strtab = Some(value),
            10 => strsz = Some(value),
            _ => {}
        }
    }
    let Some(strtab_addr) = strtab else {
        if !needed_offsets.is_empty() {
            analysis.warning = Some("ELF dynamic section has no string table".into());
        }
        return Ok(analysis);
    };
    let Some(strtab_offset) = vaddr_to_offset(&loads, strtab_addr) else {
        analysis.warning = Some("ELF string table is not in a load segment".into());
        return Ok(analysis);
    };
    let strtab_offset = match usize::try_from(strtab_offset) {
        Ok(value) => value,
        Err(_) => {
            analysis.warning = Some("ELF string table offset overflows".into());
            return Ok(analysis);
        }
    };
    let strtab_size = strsz
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or_else(|| bytes.len().saturating_sub(strtab_offset));
    for offset in needed_offsets {
        let Ok(offset) = usize::try_from(offset) else {
            continue;
        };
        if offset >= strtab_size {
            continue;
        }
        if let Some(name) = c_string(bytes, strtab_offset + offset, strtab_size - offset)
            && !name.is_empty()
        {
            analysis.needed.push(name);
        }
    }
    analysis.needed.sort();
    analysis.needed.dedup();
    Ok(analysis)
}

#[cfg(test)]
#[path = "elf_ut.rs"]
mod tests;
