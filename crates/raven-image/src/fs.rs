// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Read-only target filesystem access that never resolves a target symlink.

use sha2::{Digest, Sha256};
use std::path::Path;

use ufs_core::check::{Mode, Report};
use ufs_core::{Attr, FileType, MountOptions, StatFs, Ufs, UfsError};

use crate::blockio::FileSlice;

/// A read-only mount of the target root filesystem.
pub struct BaseFs {
    ufs: Ufs<FileSlice>,
}

/// Result of a lookup that does not follow the final component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaseEntry {
    /// No such path exists in the base image.
    Missing,
    /// The entry exists with these attributes.
    Present(Attr),
}

/// Normalize and validate an absolute target path.
pub fn normalize_target(path: &str) -> Result<String, String> {
    if !path.starts_with('/') {
        return Err(format!("target path is not absolute: {path}"));
    }
    if path.contains('\0') {
        return Err("target path contains NUL".into());
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(format!("target path traversal: {path}")),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        Ok("/".into())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

impl BaseFs {
    /// Mount a UFS filesystem slice read-only.
    pub fn open(path: &Path, offset: u64, size: u64) -> Result<Self, String> {
        let disk = FileSlice::open(path, offset, size, false)?;
        let ufs = Ufs::mount(disk, MountOptions { read_only: true })
            .map_err(|error| format!("mount UFS root read-only: {error}"))?;
        Ok(Self { ufs })
    }

    /// Filesystem capacity and free counters.
    pub fn statfs(&self) -> StatFs {
        self.ufs.statfs()
    }

    /// Look up an absolute path without following a symlink in any component.
    ///
    /// A symlink or non-directory in a parent position is reported as an error:
    /// composition never traverses through an existing target symlink.
    pub fn lstat(&mut self, path: &str) -> Result<BaseEntry, String> {
        let normalized = normalize_target(path)?;
        let parts: Vec<&str> = normalized
            .trim_start_matches('/')
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        let mut ino = self.ufs.root();
        for (index, part) in parts.iter().enumerate() {
            match self.ufs.lookup(ino, part.as_bytes()) {
                Ok(next) => {
                    let attr = self
                        .ufs
                        .getattr(next)
                        .map_err(|error| format!("stat {part}: {error}"))?;
                    if index + 1 < parts.len() && attr.kind != FileType::Directory {
                        return Err(format!(
                            "parent /{} is not a directory (type {})",
                            parts[..=index].join("/"),
                            crate::kind_name(attr.kind)
                        ));
                    }
                    ino = next;
                }
                Err(UfsError::NotFound) => return Ok(BaseEntry::Missing),
                Err(error) => return Err(format!("lookup {part}: {error}")),
            }
        }
        let attr = self
            .ufs
            .getattr(ino)
            .map_err(|error| format!("stat {normalized}: {error}"))?;
        Ok(BaseEntry::Present(attr))
    }

    /// Read a regular file selected by attributes from [`Self::lstat`].
    pub fn read_regular(&mut self, attr: &Attr) -> Result<Vec<u8>, String> {
        if attr.kind != FileType::Regular {
            return Err("expected a regular file".into());
        }
        let size = usize::try_from(attr.size).map_err(|_| "file is too large".to_string())?;
        let mut data = vec![0u8; size];
        let mut offset = 0usize;
        while offset < size {
            let read = self
                .ufs
                .read(attr.ino, offset as u64, &mut data[offset..])
                .map_err(|error| format!("read inode {}: {error}", attr.ino))?;
            if read == 0 {
                return Err(format!("short read of inode {}", attr.ino));
            }
            offset += read;
        }
        Ok(data)
    }

    /// Hash a regular file without buffering the whole content.
    pub fn hash_regular(&mut self, attr: &Attr) -> Result<String, String> {
        if attr.kind != FileType::Regular {
            return Err("expected a regular file".into());
        }
        let mut hasher = Sha256::new();
        let mut offset = 0u64;
        let mut buffer = vec![0u8; 256 * 1024];
        while offset < attr.size {
            let want = usize::try_from((attr.size - offset).min(buffer.len() as u64))
                .map_err(|_| "file size overflow".to_string())?;
            let read = self
                .ufs
                .read(attr.ino, offset, &mut buffer[..want])
                .map_err(|error| format!("read inode {}: {error}", attr.ino))?;
            if read == 0 {
                return Err(format!("short read of inode {}", attr.ino));
            }
            hasher.update(&buffer[..read]);
            offset += read as u64;
        }
        Ok(format!("{:x}", hasher.finalize()))
    }

    /// Read at most `limit` leading bytes of a regular file.
    pub fn read_prefix(&mut self, attr: &Attr, limit: usize) -> Result<Vec<u8>, String> {
        if attr.kind != FileType::Regular {
            return Err("expected a regular file".into());
        }
        let want = usize::try_from(attr.size.min(limit as u64)).unwrap_or(limit);
        let mut data = vec![0u8; want];
        let mut offset = 0usize;
        while offset < want {
            let read = self
                .ufs
                .read(attr.ino, offset as u64, &mut data[offset..])
                .map_err(|error| format!("read inode {}: {error}", attr.ino))?;
            if read == 0 {
                return Err(format!("short read of inode {}", attr.ino));
            }
            offset += read;
        }
        Ok(data)
    }

    /// Read the target of a symbolic link.
    pub fn read_link(&mut self, attr: &Attr) -> Result<String, String> {
        if attr.kind != FileType::Symlink {
            return Err("expected a symbolic link".into());
        }
        let mut buffer = vec![0u8; usize::try_from(attr.size).unwrap_or(0).max(256) + 1];
        let length = self
            .ufs
            .readlink(attr.ino, &mut buffer)
            .map_err(|error| format!("readlink inode {}: {error}", attr.ino))?;
        String::from_utf8(buffer[..length].to_vec())
            .map_err(|_| format!("symlink inode {} is not UTF-8", attr.ino))
    }

    /// List directory entry names in the target filesystem.
    pub fn read_dir(&mut self, path: &str) -> Result<Vec<String>, String> {
        let attr = match self.lstat(path)? {
            BaseEntry::Present(attr) if attr.kind == FileType::Directory => attr,
            BaseEntry::Present(_) => return Err(format!("{path} is not a directory")),
            BaseEntry::Missing => return Err(format!("{path} does not exist")),
        };
        let mut names = Vec::new();
        self.ufs
            .readdir(attr.ino, 0, &mut |entry, _| {
                if entry.name.as_slice() != b"." && entry.name.as_slice() != b".." {
                    names.push(String::from_utf8_lossy(&entry.name).into_owned());
                }
                true
            })
            .map_err(|error| format!("readdir {path}: {error}"))?;
        names.sort();
        Ok(names)
    }

    /// Read a regular file by absolute path, requiring every component to be real.
    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>, String> {
        match self.lstat(path)? {
            BaseEntry::Present(attr) => self.read_regular(&attr),
            BaseEntry::Missing => Err(format!("{path} does not exist")),
        }
    }
}

/// Open a slice and run the read-only UFS consistency check.
pub fn fsck_slice(path: &Path, offset: u64, size: u64) -> Result<Report, String> {
    let mut disk = FileSlice::open(path, offset, size, false)?;
    ufs_core::check::check(&mut disk, Mode::ReadOnly)
        .map_err(|error| format!("UFS check failed: {error}"))
}
