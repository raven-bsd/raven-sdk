// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Atomic offline composition of a base image copy.
//!
//! The base image is never modified. The output is built in a temporary file in
//! the destination directory, checked with UFS fsck, read back independently,
//! and only then renamed into place together with developer-modified metadata.

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::basefs::{BaseEntry, BaseFs, fsck_slice};
use crate::blockio::FileSlice;
use crate::{OpenedImage, Sidecars, Timespec};
use ufs_core::BlockIo;

/// Compose progress stage: copy the untouched base image into a temporary file.
pub const COMPOSE_STAGE_COPYING: &str = "Copying base image";
/// Compose progress stage: apply overlay operations.
pub const COMPOSE_STAGE_WRITING: &str = "Applying overlay";
/// Compose progress stage: verify UFS consistency and read back every entry.
pub const COMPOSE_STAGE_VERIFYING: &str = "Verifying image";
/// Compose progress stage: atomically publish output and sidecars.
pub const COMPOSE_STAGE_PUBLISHING: &str = "Publishing image";

/// Progress callback payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeProgress {
    /// Current stage label.
    pub stage: &'static str,
    /// Bytes or items completed in the stage.
    pub done: u64,
    /// Total bytes or items in the stage (zero if unknown).
    pub total: u64,
}

/// One filesystem mutation planned by the overlay layer.
#[derive(Clone, Debug)]
pub enum Mutation {
    /// Create a directory; existing directories are preserved without metadata changes.
    Mkdir {
        /// Absolute target path.
        target: String,
        /// Permission bits for a newly created directory.
        mode: u16,
        /// Owner uid.
        uid: u32,
        /// Owner gid.
        gid: u32,
        /// Modification time.
        mtime: Timespec,
    },
    /// Create or replace a regular file from a host source.
    PutFile {
        /// Absolute target path.
        target: String,
        /// Host source path (never a symlink).
        host: PathBuf,
        /// Permission bits.
        mode: u16,
        /// Owner uid.
        uid: u32,
        /// Owner gid.
        gid: u32,
        /// Modification time.
        mtime: Timespec,
        /// Expected host file size captured during planning.
        expected_size: u64,
        /// Expected host file SHA-256 captured during planning.
        expected_sha256: String,
    },
    /// Create or replace a symbolic link inside the target.
    Symlink {
        /// Absolute target path.
        target: String,
        /// Link target text stored in the UFS inode.
        link: String,
        /// Owner uid.
        uid: u32,
        /// Owner gid.
        gid: u32,
        /// Modification time.
        mtime: Timespec,
    },
    /// Remove a regular file or symbolic link without following it.
    Unlink {
        /// Absolute target path.
        target: String,
        /// Entry type that must exist at the final component before removal.
        expected: ufs_core::FileType,
    },
    /// Remove an empty directory without following links.
    Rmdir {
        /// Absolute target path.
        target: String,
        /// Entry type that must exist at the final component (must be a directory).
        expected: ufs_core::FileType,
    },
}

/// Versioned change counts recorded in a developer manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposeCounts {
    /// New entries.
    pub added: usize,
    /// Replaced entries.
    pub replaced: usize,
    /// Deleted entries.
    pub deleted: usize,
    /// Unchanged entries.
    pub unchanged: usize,
    /// Conflicting entries.
    pub conflicting: usize,
    /// Invalid entries.
    pub invalid: usize,
}

/// One planned change recorded in manifest provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeChangeRecord {
    /// Change action label.
    pub action: String,
    /// Absolute guest path.
    pub path: String,
    /// Originating overlay or interactive deletion.
    pub origin: Option<String>,
    /// Reason or note, when present.
    pub reason: Option<String>,
}

/// Composition provenance attached to a new developer manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposeProvenance {
    /// SHA-256 of the source image bytes.
    pub source_sha256: String,
    /// Versioned change counts.
    pub counts: ComposeCounts,
    /// Per-path change provenance.
    pub changes: Vec<ComposeChangeRecord>,
}

/// Successful composition result.
#[derive(Clone, Debug)]
pub struct ComposedImage {
    /// Published output image path.
    pub output: PathBuf,
    /// Output image size in bytes.
    pub size: u64,
    /// Output SHA-256.
    pub sha256: String,
    /// Number of applied operations.
    pub mutations: usize,
    /// Checksum sidecar path.
    pub checksum_path: PathBuf,
    /// Manifest sidecar path.
    pub manifest_path: PathBuf,
    /// Versioned change counts recorded for this composition.
    pub counts: ComposeCounts,
}

fn host_available_bytes(directory: &Path) -> Result<u64> {
    #[allow(unsafe_code)]
    {
        let path = CString::new(directory.as_os_str().as_bytes())
            .context("output directory contains NUL")?;
        // SAFETY: a zero-initialized statvfs is a valid out-parameter buffer.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `path` is NUL-terminated and `stat` is a valid writable
        // statvfs buffer for the duration of the call.
        if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
            return Err(std::io::Error::last_os_error()).context("statvfs output directory");
        }
        let block = if stat.f_frsize == 0 {
            stat.f_bsize as u64
        } else {
            stat.f_frsize as u64
        };
        Ok((stat.f_bavail as u64).saturating_mul(block))
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn sha256_region(path: &Path, offset: u64, size: u64) -> Result<String> {
    use std::os::unix::fs::FileExt;
    let file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut done = 0u64;
    while done < size {
        let want = usize::try_from((size - done).min(buffer.len() as u64))?;
        file.read_exact_at(&mut buffer[..want], offset + done)?;
        hasher.update(&buffer[..want]);
        done += want as u64;
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        bail!("composition cancelled");
    }
    Ok(())
}

fn copy_base(
    base: &OpenedImage,
    temp_path: &Path,
    progress: &mut dyn FnMut(ComposeProgress),
    cancel: Option<&AtomicBool>,
) -> Result<()> {
    let mut source = File::open(&base.info.path).context("open base image")?;
    let mut target = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(temp_path)
        .context("open temporary output")?;
    let total = base.info.size;
    let mut done = 0u64;
    let mut buffer = vec![0u8; 1024 * 1024];
    progress(ComposeProgress {
        stage: COMPOSE_STAGE_COPYING,
        done: 0,
        total,
    });
    loop {
        check_cancel(cancel)?;
        let read = source.read(&mut buffer).context("read base image")?;
        if read == 0 {
            break;
        }
        target
            .write_all(&buffer[..read])
            .context("write temporary output")?;
        done += read as u64;
        progress(ComposeProgress {
            stage: COMPOSE_STAGE_COPYING,
            done,
            total,
        });
    }
    ensure!(done == total, "base image changed size while copying");
    target.sync_data().context("sync copied base image")?;
    Ok(())
}

fn parent_and_name(target: &str) -> Result<(Vec<String>, String), String> {
    let normalized = crate::normalize_target(target)?;
    if normalized == "/" {
        return Err("the filesystem root cannot be replaced".into());
    }
    let parts: Vec<String> = normalized
        .trim_start_matches('/')
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    let (name, parents) = parts
        .split_last()
        .ok_or_else(|| "missing target name".to_string())?;
    Ok((parents.to_vec(), name.clone()))
}

fn resolve_parent<D: ufs_core::BlockIo>(
    ufs: &mut ufs_core::Ufs<D>,
    parents: &[String],
    target: &str,
) -> Result<ufs_core::Ino, String> {
    let mut ino = ufs.root();
    for part in parents {
        let next = ufs
            .lookup(ino, part.as_bytes())
            .map_err(|error| format!("{target}: parent {part} is missing ({error})"))?;
        let attr = ufs
            .getattr(next)
            .map_err(|error| format!("{target}: stat parent {part}: {error}"))?;
        if attr.kind != ufs_core::FileType::Directory {
            return Err(format!("{target}: parent {part} is not a directory"));
        }
        ino = next;
    }
    Ok(ino)
}

fn set_attrs<D: ufs_core::BlockIo>(
    ufs: &mut ufs_core::Ufs<D>,
    ino: ufs_core::Ino,
    mode: u16,
    uid: u32,
    gid: u32,
    mtime: Timespec,
) -> Result<(), String> {
    ufs.setattr(
        ino,
        ufs_core::SetAttr {
            mode: Some(mode),
            uid: Some(uid),
            gid: Some(gid),
            mtime: Some(mtime),
            ..ufs_core::SetAttr::default()
        },
    )
    .map_err(|error| format!("set attributes: {error}"))
}

fn open_host_source(path: &Path) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| format!("open overlay file {}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("stat overlay file {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "overlay source {} is not a regular file",
            path.display()
        ));
    }
    Ok(file)
}

fn replace_existing_for_file<D: ufs_core::BlockIo>(
    ufs: &mut ufs_core::Ufs<D>,
    parent: ufs_core::Ino,
    name: &str,
    target: &str,
) -> Result<Option<ufs_core::Ino>, String> {
    match ufs.lookup(parent, name.as_bytes()) {
        Ok(ino) => {
            let attr = ufs
                .getattr(ino)
                .map_err(|error| format!("stat {target}: {error}"))?;
            match attr.kind {
                ufs_core::FileType::Regular => Ok(Some(ino)),
                ufs_core::FileType::Symlink => {
                    ufs.unlink(parent, name.as_bytes())
                        .map_err(|error| format!("unlink {target}: {error}"))?;
                    ufs.inactive(ino)
                        .map_err(|error| format!("reclaim {target}: {error}"))?;
                    Ok(None)
                }
                ufs_core::FileType::Directory => Err(format!(
                    "{target} is a directory and cannot be replaced by a file"
                )),
                other => Err(format!(
                    "{target} is a {} and cannot be replaced",
                    crate::kind_name(other)
                )),
            }
        }
        Err(ufs_core::UfsError::NotFound) => Ok(None),
        Err(error) => Err(format!("lookup {target}: {error}")),
    }
}

fn ensure_directory_empty<D: ufs_core::BlockIo>(
    ufs: &mut ufs_core::Ufs<D>,
    ino: ufs_core::Ino,
    target: &str,
) -> Result<(), String> {
    let mut nonempty = false;
    ufs.readdir(ino, 0, &mut |entry, _| {
        if entry.name.as_slice() != b"." && entry.name.as_slice() != b".." {
            nonempty = true;
            return false;
        }
        true
    })
    .map_err(|error| format!("readdir {target}: {error}"))?;
    if nonempty {
        return Err(format!("{target} is not empty"));
    }
    Ok(())
}

fn apply_mutations(
    base: &OpenedImage,
    temp_path: &Path,
    mutations: &[Mutation],
    progress: &mut dyn FnMut(ComposeProgress),
    cancel: Option<&AtomicBool>,
) -> Result<()> {
    let disk = FileSlice::open(temp_path, base.root_offset(), base.root_size(), true)
        .map_err(anyhow::Error::msg)?;
    let mut ufs = ufs_core::Ufs::mount(disk, ufs_core::MountOptions { read_only: false })
        .map_err(|error| anyhow::anyhow!("mount UFS root writable: {error}"))?;
    let total = mutations.len() as u64;
    let mut chunk = vec![0u8; 1024 * 1024];
    for (index, mutation) in mutations.iter().enumerate() {
        check_cancel(cancel)?;
        progress(ComposeProgress {
            stage: COMPOSE_STAGE_WRITING,
            done: index as u64,
            total,
        });
        match mutation {
            Mutation::Mkdir {
                target,
                mode,
                uid,
                gid,
                mtime,
            } => {
                let (parents, name) = parent_and_name(target).map_err(anyhow::Error::msg)?;
                let parent =
                    resolve_parent(&mut ufs, &parents, target).map_err(anyhow::Error::msg)?;
                match ufs.lookup(parent, name.as_bytes()) {
                    Ok(ino) => {
                        let attr = ufs
                            .getattr(ino)
                            .map_err(|error| anyhow::anyhow!("stat {target}: {error}"))?;
                        if attr.kind != ufs_core::FileType::Directory {
                            bail!("{target} exists and is not a directory");
                        }
                        // Existing directory metadata is preserved.
                    }
                    Err(ufs_core::UfsError::NotFound) => {
                        let ino = ufs
                            .mkdir(parent, name.as_bytes(), *mode, *uid, *gid)
                            .map_err(|error| {
                                anyhow::anyhow!("create directory {target}: {error}")
                            })?;
                        set_attrs(&mut ufs, ino, *mode, *uid, *gid, *mtime)
                            .map_err(anyhow::Error::msg)?;
                    }
                    Err(error) => bail!("lookup {target}: {error}"),
                }
            }
            Mutation::PutFile {
                target,
                host,
                mode,
                uid,
                gid,
                mtime,
                expected_size,
                expected_sha256,
            } => {
                let (parents, name) = parent_and_name(target).map_err(anyhow::Error::msg)?;
                let parent =
                    resolve_parent(&mut ufs, &parents, target).map_err(anyhow::Error::msg)?;
                let mut source = open_host_source(host).map_err(anyhow::Error::msg)?;
                let metadata = source
                    .metadata()
                    .map_err(|error| anyhow::anyhow!("stat {}: {error}", host.display()))?;
                ensure!(
                    metadata.len() == *expected_size,
                    "overlay file {} changed after planning (size)",
                    host.display()
                );
                let existing = replace_existing_for_file(&mut ufs, parent, &name, target)
                    .map_err(anyhow::Error::msg)?;
                let ino = match existing {
                    Some(ino) => {
                        ufs.truncate(ino, 0)
                            .map_err(|error| anyhow::anyhow!("truncate {target}: {error}"))?;
                        ino
                    }
                    None => ufs
                        .create(parent, name.as_bytes(), *mode, *uid, *gid)
                        .map_err(|error| anyhow::anyhow!("create {target}: {error}"))?,
                };
                let mut offset = 0u64;
                let mut hasher = Sha256::new();
                loop {
                    check_cancel(cancel)?;
                    let read = source
                        .read(&mut chunk)
                        .map_err(|error| anyhow::anyhow!("read {}: {error}", host.display()))?;
                    if read == 0 {
                        break;
                    }
                    hasher.update(&chunk[..read]);
                    let written = ufs.write(ino, offset, &chunk[..read]).map_err(|error| {
                        anyhow::anyhow!(
                            "write {target} (insufficient UFS space or I/O error): {error}"
                        )
                    })?;
                    ensure!(written == read, "short write at {target}: {written}/{read}");
                    offset += read as u64;
                }
                ensure!(
                    offset == *expected_size,
                    "overlay file {} changed after planning (content)",
                    host.display()
                );
                let digest = format!("{:x}", hasher.finalize());
                ensure!(
                    &digest == expected_sha256,
                    "overlay file {} changed after planning (SHA-256)",
                    host.display()
                );
                set_attrs(&mut ufs, ino, *mode, *uid, *gid, *mtime).map_err(anyhow::Error::msg)?;
            }
            Mutation::Symlink {
                target,
                link,
                uid,
                gid,
                mtime,
            } => {
                let (parents, name) = parent_and_name(target).map_err(anyhow::Error::msg)?;
                let parent =
                    resolve_parent(&mut ufs, &parents, target).map_err(anyhow::Error::msg)?;
                if let Ok(ino) = ufs.lookup(parent, name.as_bytes()) {
                    let attr = ufs
                        .getattr(ino)
                        .map_err(|error| anyhow::anyhow!("stat {target}: {error}"))?;
                    if attr.kind == ufs_core::FileType::Directory {
                        bail!("{target} is a directory and cannot be replaced by a symlink");
                    }
                    ufs.unlink(parent, name.as_bytes())
                        .map_err(|error| anyhow::anyhow!("unlink {target}: {error}"))?;
                    ufs.inactive(ino)
                        .map_err(|error| anyhow::anyhow!("reclaim {target}: {error}"))?;
                }
                let ino = ufs
                    .symlink(parent, name.as_bytes(), link.as_bytes(), *uid, *gid)
                    .map_err(|error| anyhow::anyhow!("symlink {target}: {error}"))?;
                set_attrs(&mut ufs, ino, 0o777, *uid, *gid, *mtime).map_err(anyhow::Error::msg)?;
            }
            Mutation::Unlink { target, expected } => {
                if *expected == ufs_core::FileType::Directory {
                    bail!("unlink {target}: expected type cannot be a directory (use rmdir)");
                }
                if !matches!(
                    *expected,
                    ufs_core::FileType::Regular | ufs_core::FileType::Symlink
                ) {
                    bail!(
                        "unlink {target}: unsupported expected entry type {}",
                        crate::kind_name(*expected)
                    );
                }
                let (parents, name) = parent_and_name(target).map_err(anyhow::Error::msg)?;
                let parent =
                    resolve_parent(&mut ufs, &parents, target).map_err(anyhow::Error::msg)?;
                let ino = match ufs.lookup(parent, name.as_bytes()) {
                    Ok(ino) => ino,
                    Err(ufs_core::UfsError::NotFound) => {
                        bail!("unlink {target}: target does not exist")
                    }
                    Err(error) => bail!("lookup {target}: {error}"),
                };
                let attr = ufs
                    .getattr(ino)
                    .map_err(|error| anyhow::anyhow!("stat {target}: {error}"))?;
                if attr.kind == ufs_core::FileType::Directory {
                    bail!("{target} is a directory and cannot be unlinked");
                }
                if attr.kind != *expected {
                    bail!(
                        "{target} is a {}, expected {}",
                        crate::kind_name(attr.kind),
                        crate::kind_name(*expected)
                    );
                }
                ufs.unlink(parent, name.as_bytes())
                    .map_err(|error| anyhow::anyhow!("unlink {target}: {error}"))?;
                // `inactive` reclaims only zero-link inodes, preserving other hard links.
                ufs.inactive(ino)
                    .map_err(|error| anyhow::anyhow!("reclaim {target}: {error}"))?;
            }
            Mutation::Rmdir { target, expected } => {
                if *expected != ufs_core::FileType::Directory {
                    bail!(
                        "rmdir {target}: expected type must be directory, got {}",
                        crate::kind_name(*expected)
                    );
                }
                let (parents, name) = parent_and_name(target).map_err(anyhow::Error::msg)?;
                let parent =
                    resolve_parent(&mut ufs, &parents, target).map_err(anyhow::Error::msg)?;
                let ino = match ufs.lookup(parent, name.as_bytes()) {
                    Ok(ino) => ino,
                    Err(ufs_core::UfsError::NotFound) => {
                        bail!("rmdir {target}: target does not exist")
                    }
                    Err(error) => bail!("lookup {target}: {error}"),
                };
                let attr = ufs
                    .getattr(ino)
                    .map_err(|error| anyhow::anyhow!("stat {target}: {error}"))?;
                if attr.kind != ufs_core::FileType::Directory {
                    bail!(
                        "{target} is a {}, expected directory",
                        crate::kind_name(attr.kind)
                    );
                }
                ensure_directory_empty(&mut ufs, ino, target).map_err(anyhow::Error::msg)?;
                ufs.rmdir(parent, name.as_bytes())
                    .map_err(|error| anyhow::anyhow!("rmdir {target}: {error}"))?;
                ufs.inactive(ino)
                    .map_err(|error| anyhow::anyhow!("reclaim {target}: {error}"))?;
            }
        }
    }
    check_cancel(cancel)?;
    progress(ComposeProgress {
        stage: COMPOSE_STAGE_WRITING,
        done: total,
        total,
    });
    ufs.sync()
        .map_err(|error| anyhow::anyhow!("sync UFS root: {error}"))?;
    let mut disk = ufs
        .unmount()
        .map_err(|error| anyhow::anyhow!("unmount UFS root: {error}"))?;
    disk.flush()
        .map_err(|_| anyhow::anyhow!("flush UFS image"))?;
    disk.sync().map_err(anyhow::Error::msg)?;
    Ok(())
}

fn validate_unchanged_layout(
    base: &OpenedImage,
    temp_path: &Path,
    temp_size: u64,
) -> Result<Vec<raven_proto_block::gpt::Partition>> {
    ensure!(
        temp_size == base.info.size,
        "output image size changed unexpectedly"
    );
    let file = File::open(temp_path)?;
    struct Source(File, u64);
    impl raven_proto_block::gpt::SectorSource for Source {
        fn total_sectors(&self) -> u64 {
            self.1
        }
        fn read_sectors(
            &mut self,
            lba: u64,
            buffer: &mut [u8],
        ) -> Result<(), raven_proto_block::gpt::GptError> {
            use std::os::unix::fs::FileExt;
            self.0
                .read_exact_at(buffer, lba * 512)
                .map_err(|_| raven_proto_block::gpt::GptError::Io)
        }
    }
    let mut source = Source(file, temp_size / 512);
    let gpt = raven_proto_block::gpt::scan_device(&mut source)
        .map_err(|error| anyhow::anyhow!("output GPT is invalid: {error:?}"))?;
    ensure!(
        gpt.noncanonical_backup_lba.is_none(),
        "output GPT backup is not canonical"
    );
    ensure!(
        gpt.partitions == base.parts,
        "output GPT partitions changed"
    );
    let before = sha256_region(
        &base.info.path,
        base.info.boot.start_byte,
        base.info.boot.size_bytes,
    )?;
    let after = sha256_region(
        temp_path,
        base.info.boot.start_byte,
        base.info.boot.size_bytes,
    )?;
    ensure!(before == after, "FAT boot partition contents changed");
    Ok(gpt.partitions)
}

fn mutation_target(mutation: &Mutation) -> &str {
    match mutation {
        Mutation::Mkdir { target, .. }
        | Mutation::PutFile { target, .. }
        | Mutation::Symlink { target, .. }
        | Mutation::Unlink { target, .. }
        | Mutation::Rmdir { target, .. } => target,
    }
}

fn path_within(ancestor: &str, path: &str) -> bool {
    path == ancestor
        || path
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn parent_of(target: &str) -> Result<String, String> {
    let (parents, _) = parent_and_name(target)?;
    if parents.is_empty() {
        Ok("/".into())
    } else {
        Ok(format!("/{}", parents.join("/")))
    }
}

fn has_explicit_removed_ancestor(mutations: &[Mutation], target: &str) -> bool {
    mutations.iter().any(|mutation| match mutation {
        Mutation::Rmdir {
            target: ancestor, ..
        } => ancestor != target && path_within(ancestor, target),
        _ => false,
    })
}

fn verify_absent(fs: &mut BaseFs, mutations: &[Mutation], target: &str) -> Result<()> {
    match fs.lstat(target).map_err(anyhow::Error::msg)? {
        BaseEntry::Present(_) => bail!("read-back {target}: entry still exists"),
        BaseEntry::Missing => {
            // A missing final component is valid only when its parent still
            // exists, or when an ancestor directory was explicitly removed.
            let parent = parent_of(target).map_err(anyhow::Error::msg)?;
            match fs.lstat(&parent).map_err(anyhow::Error::msg)? {
                BaseEntry::Present(attr) if attr.kind == ufs_core::FileType::Directory => Ok(()),
                BaseEntry::Present(_) => {
                    bail!("read-back {target}: parent {parent} is not a directory")
                }
                BaseEntry::Missing => {
                    if has_explicit_removed_ancestor(mutations, target) {
                        Ok(())
                    } else {
                        bail!(
                            "read-back {target}: missing ancestor {parent} was not explicitly removed"
                        )
                    }
                }
            }
        }
    }
}

fn verify_mutations(base: &OpenedImage, temp_path: &Path, mutations: &[Mutation]) -> Result<()> {
    let mut fs = BaseFs::open(temp_path, base.root_offset(), base.root_size())
        .map_err(anyhow::Error::msg)?;
    for (index, mutation) in mutations.iter().enumerate() {
        let target = mutation_target(mutation);
        // Later operations on the same path determine its final state.
        let superseded_same_path = mutations[index + 1..]
            .iter()
            .any(|later| mutation_target(later) == target);
        // A later explicit subtree removal also determines the final state.
        let superseded_by_subtree = mutations[index + 1..].iter().any(|later| match later {
            Mutation::Rmdir {
                target: ancestor, ..
            } => ancestor != target && path_within(ancestor, target),
            _ => false,
        });
        if superseded_same_path || superseded_by_subtree {
            continue;
        }
        match mutation {
            Mutation::Mkdir {
                target,
                mode,
                uid,
                gid,
                ..
            } => match fs.lstat(target).map_err(anyhow::Error::msg)? {
                BaseEntry::Present(attr) => {
                    ensure!(
                        attr.kind == ufs_core::FileType::Directory,
                        "read-back {target}: not a directory"
                    );
                    // Newly created directories must carry the overlay metadata.
                    ensure!(
                        attr.mode == *mode && attr.uid == *uid && attr.gid == *gid,
                        "read-back {target}: directory metadata mismatch"
                    );
                }
                BaseEntry::Missing => bail!("read-back {target}: directory missing"),
            },
            Mutation::PutFile {
                target,
                host: _,
                mode,
                uid,
                gid,
                expected_size,
                expected_sha256,
                ..
            } => match fs.lstat(target).map_err(anyhow::Error::msg)? {
                BaseEntry::Present(attr) => {
                    ensure!(
                        attr.kind == ufs_core::FileType::Regular,
                        "read-back {target}: not a regular file"
                    );
                    ensure!(
                        attr.size == *expected_size,
                        "read-back {target}: size mismatch"
                    );
                    ensure!(
                        attr.mode == *mode && attr.uid == *uid && attr.gid == *gid,
                        "read-back {target}: ownership or permissions mismatch"
                    );
                    let digest = fs.hash_regular(&attr).map_err(anyhow::Error::msg)?;
                    ensure!(
                        &digest == expected_sha256,
                        "read-back {target}: content mismatch"
                    );
                }
                BaseEntry::Missing => bail!("read-back {target}: file missing"),
            },
            Mutation::Symlink {
                target,
                link,
                uid,
                gid,
                ..
            } => match fs.lstat(target).map_err(anyhow::Error::msg)? {
                BaseEntry::Present(attr) => {
                    ensure!(
                        attr.kind == ufs_core::FileType::Symlink,
                        "read-back {target}: not a symbolic link"
                    );
                    ensure!(
                        attr.uid == *uid && attr.gid == *gid,
                        "read-back {target}: symlink ownership mismatch"
                    );
                    let actual = fs.read_link(&attr).map_err(anyhow::Error::msg)?;
                    ensure!(
                        actual == *link,
                        "read-back {target}: symlink target mismatch"
                    );
                }
                BaseEntry::Missing => bail!("read-back {target}: symlink missing"),
            },
            Mutation::Unlink { target, .. } | Mutation::Rmdir { target, .. } => {
                verify_absent(&mut fs, mutations, target)?;
            }
        }
    }
    Ok(())
}

fn write_sidecar_temp(directory: &Path, contents: &[u8]) -> Result<tempfile::NamedTempFile> {
    let mut file =
        tempfile::NamedTempFile::new_in(directory).context("create sidecar temp file")?;
    file.write_all(contents)
        .context("write sidecar temp file")?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    file.as_file()
        .sync_all()
        .context("sync sidecar temp file")?;
    Ok(file)
}

fn sync_directory(directory: &Path) {
    if let Ok(dir) = File::open(directory) {
        let _ = dir.sync_all();
    }
}

fn manifest_json(
    base: &OpenedImage,
    output_name: &str,
    sha256: &str,
    size: u64,
    mutations: &[Mutation],
    partitions: &[raven_proto_block::gpt::Partition],
    provenance: Option<&ComposeProvenance>,
) -> serde_json::Value {
    let layout: Vec<serde_json::Value> = partitions
        .iter()
        .map(|part| {
            serde_json::json!({
                "index": part.index,
                "name": part.name,
                "start_lba": part.start_lba,
                "sectors": part.sectors(),
            })
        })
        .collect();
    let counts = provenance
        .map(|value| &value.counts)
        .cloned()
        .unwrap_or_default();
    let changes: Vec<serde_json::Value> = provenance
        .map(|value| {
            value
                .changes
                .iter()
                .map(|change| {
                    serde_json::json!({
                        "action": change.action,
                        "path": change.path,
                        "origin": change.origin,
                        "reason": change.reason,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    serde_json::json!({
        "kind": "raven-sdk-composed-image",
        "developer_modified": true,
        "verification": "developer-modified",
        "official": false,
        "sha256": sha256,
        "size": size,
        "base_sha256": base.info.sha256,
        "version": base.info.version,
        "profile": base.info.profile,
        "platform": base.info.platform,
        "architecture": base.info.architecture,
        "kernel_revision": base.info.kernel_revision,
        "revision": base.info.revision,
        "image_name": output_name,
        "overlay_operations": mutations.len(),
        "composition": {
            "schema": 1,
            "source_sha256": provenance
                .map(|value| value.source_sha256.clone())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| base.info.sha256.clone()),
            "counts": {
                "added": counts.added,
                "replaced": counts.replaced,
                "deleted": counts.deleted,
                "unchanged": counts.unchanged,
                "conflicting": counts.conflicting,
                "invalid": counts.invalid,
            },
            "changes": changes,
        },
        "partitions": layout,
    })
}

/// Compose overlays into a new image without touching the base image.
pub fn compose_image(
    base: &OpenedImage,
    mutations: &[Mutation],
    output: &Path,
    progress: &mut dyn FnMut(ComposeProgress),
    cancel: Option<&AtomicBool>,
) -> Result<ComposedImage> {
    compose_image_with_provenance(base, mutations, None, output, progress, cancel)
}

/// Compose overlays and deletions and record versioned provenance in the manifest.
pub fn compose_image_with_provenance(
    base: &OpenedImage,
    mutations: &[Mutation],
    provenance: Option<&ComposeProvenance>,
    output: &Path,
    progress: &mut dyn FnMut(ComposeProgress),
    cancel: Option<&AtomicBool>,
) -> Result<ComposedImage> {
    check_cancel(cancel)?;
    let output_name = output
        .file_name()
        .and_then(|name| name.to_str())
        .context("output filename is not UTF-8")?;
    ensure!(!output_name.is_empty(), "output filename must not be empty");
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    ensure!(
        parent.is_dir(),
        "output directory does not exist: {}",
        parent.display()
    );
    ensure!(
        !output.exists() && !output.is_symlink(),
        "output image already exists: {}",
        output.display()
    );
    let sidecars = Sidecars::for_image(output).context("derive output sidecar names")?;
    ensure!(
        !sidecars.checksum.exists() && !sidecars.manifest.exists(),
        "output sidecar already exists for {}",
        output.display()
    );
    // Host space guard before creating any temporary data.
    let mutation_bytes: u64 = mutations
        .iter()
        .map(|mutation| match mutation {
            Mutation::PutFile { expected_size, .. } => *expected_size,
            _ => 0,
        })
        .sum();
    let need_host = base
        .info
        .size
        .saturating_add(mutation_bytes)
        .saturating_add(8 * 1024 * 1024);
    let available = host_available_bytes(parent)?;
    ensure!(
        available >= need_host,
        "insufficient host disk space: need {} bytes, available {} bytes",
        need_host,
        available
    );

    let temp = tempfile::NamedTempFile::new_in(parent).context("create temporary output image")?;
    let temp_path = temp.path().to_path_buf();
    let result = (|| -> Result<(String, u64, Vec<raven_proto_block::gpt::Partition>)> {
        copy_base(base, &temp_path, progress, cancel)?;
        apply_mutations(base, &temp_path, mutations, progress, cancel)?;
        progress(ComposeProgress {
            stage: COMPOSE_STAGE_VERIFYING,
            done: 0,
            total: mutations.len() as u64,
        });
        let report = fsck_slice(&temp_path, base.root_offset(), base.root_size())
            .map_err(anyhow::Error::msg)?;
        ensure!(
            report.findings.is_empty() && report.clean_after,
            "composed image UFS check found {} issue(s)",
            report.findings.len()
        );
        verify_mutations(base, &temp_path, mutations)?;
        let bytes = temp.as_file().metadata()?.len();
        let partitions = validate_unchanged_layout(base, &temp_path, bytes)?;
        let sha = sha256_file(&temp_path)?;
        progress(ComposeProgress {
            stage: COMPOSE_STAGE_VERIFYING,
            done: mutations.len() as u64,
            total: mutations.len() as u64,
        });
        Ok((sha, bytes, partitions))
    })();
    let (sha256, size, partitions) = match result {
        Ok(value) => value,
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
    };
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))
        .context("set output permissions")?;
    temp.as_file().sync_all().context("sync output image")?;
    check_cancel(cancel)?;
    let manifest = manifest_json(
        base,
        output_name,
        &sha256,
        size,
        mutations,
        &partitions,
        provenance,
    );
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let checksum_bytes = format!("{sha256}  {output_name}\n");
    let checksum_temp = write_sidecar_temp(parent, checksum_bytes.as_bytes())?;
    let manifest_temp = write_sidecar_temp(parent, &manifest_bytes)?;
    progress(ComposeProgress {
        stage: COMPOSE_STAGE_PUBLISHING,
        done: 0,
        total: 1,
    });
    // Publish the complete image first, then its checksum, then the manifest as
    // the commit marker. Any earlier interruption leaves an unverified image.
    let _final_temp = temp
        .persist_noclobber(output)
        .map_err(|error| anyhow::anyhow!("publish output image: {}", error.error))?;
    if let Err(error) = checksum_temp.persist_noclobber(&sidecars.checksum) {
        let _ = fs::remove_file(output);
        let _ = fs::remove_file(&sidecars.checksum);
        return Err(anyhow::anyhow!("publish checksum sidecar: {}", error.error));
    }
    if let Err(error) = manifest_temp.persist_noclobber(&sidecars.manifest) {
        let _ = fs::remove_file(output);
        let _ = fs::remove_file(&sidecars.checksum);
        return Err(anyhow::anyhow!("publish manifest sidecar: {}", error.error));
    }
    sync_directory(parent);
    progress(ComposeProgress {
        stage: COMPOSE_STAGE_PUBLISHING,
        done: 1,
        total: 1,
    });
    Ok(ComposedImage {
        output: output.to_path_buf(),
        size,
        sha256,
        mutations: mutations.len(),
        checksum_path: sidecars.checksum,
        manifest_path: sidecars.manifest,
        counts: provenance
            .map(|value| value.counts.clone())
            .unwrap_or_default(),
    })
}
