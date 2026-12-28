// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Host helper for the tutorial cross-build.
//!
//! The current precompiled `aarch64-unknown-ravenbsd` Rust `std` carries text
//! relocations. The RavenBSD loader rejects `DF_TEXTREL`, so this tool applies
//! the same rewrite as RavenBSD's `xtask` build helper: make the affected
//! read-only load segment writable and clear `DT_TEXTREL`/`DF_TEXTREL`.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const DT_NULL: i64 = 0;
const DT_RELA: i64 = 7;
const DT_RELASZ: i64 = 8;
const DT_RELAENT: i64 = 9;
const DT_TEXTREL: i64 = 22;
const DT_FLAGS: i64 = 30;
const DF_TEXTREL: u64 = 0x4;

struct ProgramHeader {
    table_offset: usize,
    kind: u32,
    flags: u32,
    file_offset: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16, String> {
    let raw: [u8; 2] = data
        .get(offset..offset + 2)
        .ok_or_else(|| "truncated ELF".to_string())?
        .try_into()
        .map_err(|_| "truncated ELF".to_string())?;
    Ok(u16::from_le_bytes(raw))
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32, String> {
    let raw: [u8; 4] = data
        .get(offset..offset + 4)
        .ok_or_else(|| "truncated ELF".to_string())?
        .try_into()
        .map_err(|_| "truncated ELF".to_string())?;
    Ok(u32::from_le_bytes(raw))
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64, String> {
    let raw: [u8; 8] = data
        .get(offset..offset + 8)
        .ok_or_else(|| "truncated ELF".to_string())?
        .try_into()
        .map_err(|_| "truncated ELF".to_string())?;
    Ok(u64::from_le_bytes(raw))
}

fn write_u32(data: &mut [u8], offset: usize, value: u32) -> Result<(), String> {
    let slot = data
        .get_mut(offset..offset + 4)
        .ok_or_else(|| "truncated ELF".to_string())?;
    slot.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn write_u64(data: &mut [u8], offset: usize, value: u64) -> Result<(), String> {
    let slot = data
        .get_mut(offset..offset + 8)
        .ok_or_else(|| "truncated ELF".to_string())?;
    slot.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn file_offset(headers: &[ProgramHeader], address: u64) -> Option<usize> {
    headers.iter().find_map(|header| {
        if header.kind != PT_LOAD {
            return None;
        }
        let end = header.vaddr.checked_add(header.memsz)?;
        if address >= header.vaddr && address < end {
            let offset = header.file_offset.checked_add(address - header.vaddr)?;
            usize::try_from(offset).ok()
        } else {
            None
        }
    })
}

fn patch(path: &Path) -> Result<String, String> {
    let mut data = fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    if data.get(..4) != Some(b"\x7fELF") {
        return Err(format!("{} is not an ELF file", path.display()));
    }
    if data.get(4) != Some(&2) || data.get(5) != Some(&1) {
        return Err("expected a 64-bit little-endian ELF".into());
    }
    if read_u16(&data, 18)? != 183 {
        return Err(format!("{} is not AArch64", path.display()));
    }
    let phoff = usize::try_from(read_u64(&data, 0x20)?).map_err(|_| "program header offset")?;
    let phentsize = usize::from(read_u16(&data, 0x36)?);
    let phnum = usize::from(read_u16(&data, 0x38)?);
    if phentsize < 56 || phnum == 0 {
        return Err("invalid program header table".into());
    }
    let table_end = phoff
        .checked_add(phnum.checked_mul(phentsize).ok_or("program header size")?)
        .ok_or("program header table overflow")?;
    if table_end > data.len() {
        return Err("truncated program header table".into());
    }
    let mut headers = Vec::with_capacity(phnum);
    for index in 0..phnum {
        let offset = phoff + index * phentsize;
        headers.push(ProgramHeader {
            table_offset: offset,
            kind: read_u32(&data, offset)?,
            flags: read_u32(&data, offset + 4)?,
            file_offset: read_u64(&data, offset + 8)?,
            vaddr: read_u64(&data, offset + 16)?,
            filesz: read_u64(&data, offset + 32)?,
            memsz: read_u64(&data, offset + 40)?,
        });
    }
    let Some(dynamic) = headers.iter().find(|header| header.kind == PT_DYNAMIC) else {
        return Ok(format!("{}: no dynamic section", path.display()));
    };
    let dynamic_offset = usize::try_from(dynamic.file_offset).map_err(|_| "dynamic offset")?;
    let dynamic_len = usize::try_from(dynamic.filesz).map_err(|_| "dynamic size")?;
    let dynamic_end = dynamic_offset
        .checked_add(dynamic_len)
        .ok_or("dynamic section overflow")?;
    if dynamic_end > data.len() {
        return Err("truncated dynamic section".into());
    }
    let mut entries = Vec::new();
    let mut cursor = dynamic_offset;
    loop {
        if cursor + 16 > dynamic_end {
            return Err("unterminated dynamic table".into());
        }
        let tag = read_u64(&data, cursor)? as i64;
        let value = read_u64(&data, cursor + 8)?;
        cursor += 16;
        if tag == DT_NULL {
            break;
        }
        entries.push((tag, value));
    }
    let has_textrel = entries.iter().any(|(tag, _)| *tag == DT_TEXTREL)
        || entries
            .iter()
            .any(|(tag, value)| *tag == DT_FLAGS && value & DF_TEXTREL != 0);
    if !has_textrel {
        return Ok(format!("{}: no textrel flag", path.display()));
    }
    let mut rela = None;
    let mut relasz = 0u64;
    let mut relaent = 24u64;
    for (tag, value) in &entries {
        match *tag {
            DT_RELA => rela = Some(*value),
            DT_RELASZ => relasz = *value,
            DT_RELAENT => relaent = *value,
            _ => {}
        }
    }
    let rela = rela.ok_or("textrel flag without DT_RELA")?;
    if relaent < 24 {
        return Err("short RELA entry".into());
    }
    let rela_offset = file_offset(&headers, rela).ok_or("RELA is not in a load segment")?;
    let relaent = usize::try_from(relaent).map_err(|_| "RELA entry size")?;
    let relasz = usize::try_from(relasz).map_err(|_| "RELA size")?;
    let mut targets = BTreeSet::new();
    for index in 0..relasz / relaent {
        let offset = rela_offset
            .checked_add(index.checked_mul(relaent).ok_or("RELA offset")?)
            .ok_or("RELA offset")?;
        let target = read_u64(&data, offset)?;
        for header in &headers {
            if header.kind != PT_LOAD
                || target < header.vaddr
                || target >= header.vaddr.saturating_add(header.memsz)
            {
                continue;
            }
            if header.flags & PF_R != 0 && header.flags & (PF_W | PF_X) == 0 {
                targets.insert(header.table_offset);
            }
            break;
        }
    }
    for offset in &targets {
        let flags = read_u32(&data, offset + 4)? | PF_W;
        write_u32(&mut data, offset + 4, flags)?;
    }
    let mut rewritten = Vec::new();
    for (tag, value) in entries {
        if tag == DT_TEXTREL {
            continue;
        }
        let value = if tag == DT_FLAGS {
            value & !DF_TEXTREL
        } else {
            value
        };
        rewritten.push((tag, value));
    }
    let needed = (rewritten.len() + 1)
        .checked_mul(16)
        .ok_or("dynamic table size")?;
    if needed > dynamic_len {
        return Err("dynamic table too small after patch".into());
    }
    let mut write = dynamic_offset;
    for (tag, value) in rewritten {
        write_u64(&mut data, write, tag as u64)?;
        write_u64(&mut data, write + 8, value)?;
        write += 16;
    }
    write_u64(&mut data, write, 0)?;
    write_u64(&mut data, write + 8, 0)?;
    write += 16;
    while write < dynamic_end {
        write_u64(&mut data, write, 0)?;
        write_u64(&mut data, write + 8, 0)?;
        write += 16;
    }
    fs::write(path, data).map_err(|error| format!("write {}: {error}", path.display()))?;
    Ok(format!(
        "{}: cleared aarch64 textrel ({} segment(s) made writable)",
        path.display(),
        targets.len()
    ))
}

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: patch-textrel BINARY");
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("usage: patch-textrel BINARY");
        return ExitCode::from(2);
    }
    match patch(Path::new(&path)) {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("patch-textrel: {error}");
            ExitCode::FAILURE
        }
    }
}
