// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! File-backed UFS block slice. All I/O stays inside the selected partition.

use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
use std::path::Path;

use ufs_core::{BlockIo, IoError};

/// A bounded, byte-addressed view of a regular file.
#[derive(Debug)]
pub struct FileSlice {
    file: File,
    base: u64,
    size: u64,
    writable: bool,
}

impl FileSlice {
    /// Open a regular image file and restrict access to `offset..offset + size`.
    pub fn open(path: &Path, offset: u64, size: u64, writable: bool) -> Result<Self, String> {
        if writable && path.is_symlink() {
            return Err(format!(
                "refusing symlinked image target {}",
                path.display()
            ));
        }
        let mut options = OpenOptions::new();
        options.read(true);
        if writable {
            options.write(true);
        }
        let file = options
            .open(path)
            .map_err(|error| format!("open {}: {error}", path.display()))?;
        let metadata = file
            .metadata()
            .map_err(|error| format!("stat {}: {error}", path.display()))?;
        if !metadata.is_file() {
            return Err(format!("expected a regular image: {}", path.display()));
        }
        let len = metadata.len();
        let end = offset
            .checked_add(size)
            .ok_or_else(|| "UFS slice overflows".to_string())?;
        if size == 0 || end > len {
            return Err(format!(
                "UFS slice {offset}+{size} exceeds {} ({len} bytes)",
                path.display()
            ));
        }
        Ok(Self {
            file,
            base: offset,
            size,
            writable,
        })
    }

    /// Flush backing file data.
    pub fn sync(&self) -> Result<(), String> {
        if self.writable {
            self.file
                .sync_data()
                .map_err(|error| format!("sync image: {error}"))?;
        }
        Ok(())
    }

    /// Read the whole slice through the filesystem engine.
    pub fn file(&self) -> &File {
        &self.file
    }

    pub(crate) fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), IoError> {
        let end = offset.checked_add(buf.len() as u64).ok_or(IoError)?;
        if end > self.size {
            return Err(IoError);
        }
        self.file
            .read_exact_at(buf, self.base + offset)
            .map_err(|_| IoError)
    }
}

impl BlockIo for FileSlice {
    fn size_bytes(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), IoError> {
        self.read_exact_at(offset, buf)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), IoError> {
        if !self.writable {
            return Err(IoError);
        }
        let end = offset.checked_add(buf.len() as u64).ok_or(IoError)?;
        if end > self.size {
            return Err(IoError);
        }
        match self.file.write_all_at(buf, self.base + offset) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::Interrupted => Err(IoError),
            Err(_) => Err(IoError),
        }
    }

    fn flush(&mut self) -> Result<(), IoError> {
        if self.writable {
            self.file.sync_data().map_err(|_| IoError)?;
        }
        Ok(())
    }
}
