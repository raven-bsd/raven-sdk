// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Host overlay traversal, deterministic merging, filesystem diff planning,
//! ELF validation, dependency reporting and UFS capacity accounting.

use anyhow::{Context, Result, bail, ensure};
use raven_image::{
    BaseEntry, BaseFs, Mutation, OpenedImage, RootFsInfo, Timespec, human_bytes, normalize_target,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::effective::{
    EffectiveEntry, EffectiveNode, EffectiveTree, EntryMetadata, EntryOrigin, GuestSource,
    PendingState, RemovalKind, SourceEntry, TreeError,
};
use crate::elf::{ElfAnalysis, ElfArch, analyze_elf, is_elf, parse_arch};
use crate::manifest::{OVERLAY_MANIFEST_FILENAME, OverlayManifest, load_overlay_manifest};

const ROOT_UID: u32 = 0;
const ROOT_GID: u32 = 0;
const MAX_ELF_ANALYSIS_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PREFIX: usize = 64;

/// Preview classification of one target path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// New entry added to the base image.
    Added,
    /// Existing entry replaced or its metadata changed.
    Replaced,
    /// Existing entry removed from the effective guest filesystem.
    Deleted,
    /// Entry already matches the overlay.
    Unchanged,
    /// Unresolvable type or parent conflict.
    Conflicting,
    /// Unsafe path, unsupported file or architecture mismatch.
    Invalid,
}

impl ChangeKind {
    /// Single-character preview marker.
    pub fn marker(self) -> char {
        match self {
            Self::Added => '+',
            Self::Replaced => '~',
            Self::Deleted => '-',
            Self::Unchanged => '=',
            Self::Conflicting => '!',
            Self::Invalid => 'x',
        }
    }

    /// Human-readable status.
    pub fn label(self) -> &'static str {
        match self {
            Self::Added => "Added",
            Self::Replaced => "Replaced",
            Self::Deleted => "Deleted",
            Self::Unchanged => "Unchanged",
            Self::Conflicting => "Conflicting",
            Self::Invalid => "Invalid",
        }
    }

    /// Whether this status blocks composition.
    pub fn blocks(self) -> bool {
        matches!(self, Self::Conflicting | Self::Invalid)
    }
}

/// Kind of filesystem object described by a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// Regular file.
    File,
    /// Directory.
    Directory,
    /// Symbolic link.
    Symlink,
    /// Unsupported special file.
    Special,
}

impl EntryKind {
    /// Display name.
    pub fn label(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "dir",
            Self::Symlink => "symlink",
            Self::Special => "special",
        }
    }
}

/// Attributes of a guest filesystem entry before a planned change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryAttributes {
    /// Object kind.
    pub kind: EntryKind,
    /// Permission and set-id bits.
    pub mode: u16,
    /// Owner user id.
    pub uid: u32,
    /// Owner group id.
    pub gid: u32,
    /// Content size in bytes.
    pub size: u64,
    /// Modification time.
    pub mtime: Timespec,
}

impl EntryAttributes {
    fn from_metadata(kind: EntryKind, metadata: &EntryMetadata) -> Self {
        Self {
            kind,
            mode: metadata.mode,
            uid: metadata.uid,
            gid: metadata.gid,
            size: metadata.size,
            mtime: metadata.mtime,
        }
    }
}

/// One preview change with provenance and reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// Absolute target path.
    pub path: String,
    /// Change classification.
    pub kind: ChangeKind,
    /// Object kind.
    pub entry: EntryKind,
    /// Content size in bytes (link target length for symlinks).
    pub size: u64,
    /// One-based overlay index that supplied the final entry.
    pub overlay_index: Option<usize>,
    /// Overlay root directory that supplied the entry.
    pub overlay_root: Option<PathBuf>,
    /// Human-readable reason for conflicts and invalid entries.
    pub reason: Option<String>,
    /// Non-blocking note (for example an ordered override).
    pub note: Option<String>,
    /// Attributes of the base entry before this change, when one existed.
    pub before: Option<EntryAttributes>,
}

/// UFS capacity accounting for the planned overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceEstimate {
    /// Additional bytes estimated to be required.
    pub required_bytes: u64,
    /// Bytes currently available in the base root filesystem.
    pub available_bytes: u64,
    /// Total base root filesystem capacity.
    pub capacity_bytes: u64,
    /// Additional inodes required.
    pub required_inodes: u64,
    /// Free inodes in the base root filesystem.
    pub free_inodes: u64,
    /// True when both byte and inode estimates fit.
    pub sufficient: bool,
}

impl SpaceEstimate {
    /// Shortfall in bytes when insufficient.
    pub fn shortage_bytes(&self) -> u64 {
        self.required_bytes.saturating_sub(self.available_bytes)
    }

    /// Shortfall in inodes when insufficient.
    pub fn shortage_inodes(&self) -> u64 {
        self.required_inodes.saturating_sub(self.free_inodes)
    }

    /// Explain any byte or inode shortage, or return `None` when sufficient.
    pub fn shortage_summary(&self) -> Option<String> {
        if self.sufficient {
            return None;
        }
        let mut parts = Vec::new();
        if self.required_bytes > self.available_bytes {
            parts.push(format!(
                "{} bytes required, {} bytes available ({} byte shortage)",
                self.required_bytes,
                self.available_bytes,
                self.shortage_bytes()
            ));
        }
        if self.required_inodes > self.free_inodes {
            parts.push(format!(
                "{} inodes required, {} free ({} inode shortage)",
                self.required_inodes,
                self.free_inodes,
                self.shortage_inodes()
            ));
        }
        if parts.is_empty() {
            parts.push("planner marked the capacity estimate insufficient".into());
        }
        Some(parts.join("; "))
    }

    /// Human-readable capacity explanation including shortages.
    pub fn explanation(&self) -> String {
        match self.shortage_summary() {
            Some(shortage) => format!("insufficient UFS space: {shortage}"),
            None => format!(
                "peak additional {} bytes and {} inodes fit within {} available bytes and {} free inodes",
                self.required_bytes, self.required_inodes, self.available_bytes, self.free_inodes
            ),
        }
    }
}

/// Counts of plan change classifications.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChangeTotals {
    /// New entries.
    pub added: usize,
    /// Replaced entries.
    pub replaced: usize,
    /// Removed entries.
    pub deleted: usize,
    /// Unchanged entries and visible no-ops.
    pub unchanged: usize,
    /// Conflicting entries.
    pub conflicting: usize,
    /// Invalid entries.
    pub invalid: usize,
}

/// Final overlay composition plan.
#[derive(Clone, Debug)]
pub struct Plan {
    /// Preview changes sorted by target path.
    pub changes: Vec<Change>,
    /// Ordered UFS mutations (parents before children).
    pub mutations: Vec<Mutation>,
    /// Capacity estimate.
    pub space: SpaceEstimate,
    /// ELF architecture derived from the selected target image.
    pub target_arch: Option<ElfArch>,
    /// Image path or reason used to derive the target architecture.
    pub target_arch_source: Option<String>,
    /// Non-fatal notes and warnings.
    pub warnings: Vec<String>,
    /// Missing dynamic library dependencies (best effort, reliably determinable).
    pub missing_libraries: Vec<String>,
    /// Overlay directories in the order provided.
    pub overlay_dirs: Vec<PathBuf>,
    /// Base root filesystem info.
    pub root_fs: RootFsInfo,
}

impl Plan {
    /// True if any conflict, invalid entry or capacity problem blocks composition.
    pub fn has_blocking_issues(&self) -> bool {
        !self.space.sufficient || self.changes.iter().any(|change| change.kind.blocks())
    }

    /// Count changes of one kind.
    pub fn count(&self, kind: ChangeKind) -> usize {
        self.changes
            .iter()
            .filter(|change| change.kind == kind)
            .count()
    }

    /// Consistent totals for every change classification.
    pub fn totals(&self) -> ChangeTotals {
        ChangeTotals {
            added: self.count(ChangeKind::Added),
            replaced: self.count(ChangeKind::Replaced),
            deleted: self.count(ChangeKind::Deleted),
            unchanged: self.count(ChangeKind::Unchanged),
            conflicting: self.count(ChangeKind::Conflicting),
            invalid: self.count(ChangeKind::Invalid),
        }
    }

    /// Number of added changes.
    pub fn added_count(&self) -> usize {
        self.count(ChangeKind::Added)
    }

    /// Number of replaced changes.
    pub fn replaced_count(&self) -> usize {
        self.count(ChangeKind::Replaced)
    }

    /// Number of deleted changes.
    pub fn deleted_count(&self) -> usize {
        self.count(ChangeKind::Deleted)
    }

    /// Number of unchanged entries and visible no-ops.
    pub fn unchanged_count(&self) -> usize {
        self.count(ChangeKind::Unchanged)
    }

    /// Number of conflicting entries.
    pub fn conflict_count(&self) -> usize {
        self.count(ChangeKind::Conflicting)
    }

    /// Number of invalid entries.
    pub fn invalid_count(&self) -> usize {
        self.count(ChangeKind::Invalid)
    }

    /// Total size of added and replaced file content.
    pub fn incoming_bytes(&self) -> u64 {
        self.changes
            .iter()
            .filter(|change| {
                change.entry != EntryKind::Directory
                    && matches!(
                        change.kind,
                        ChangeKind::Added | ChangeKind::Replaced | ChangeKind::Unchanged
                    )
            })
            .map(|change| change.size)
            .sum()
    }

    /// Human-readable blocking reasons including capacity and change conflicts.
    pub fn blocking_reasons(&self) -> Vec<String> {
        let mut reasons = Vec::new();
        if let Some(shortage) = self.space.shortage_summary() {
            reasons.push(shortage);
        }
        for change in &self.changes {
            if change.kind.blocks() {
                reasons.push(format!(
                    "{} ({}): {}",
                    change.path,
                    change.kind.label(),
                    change.reason.as_deref().unwrap_or("blocked")
                ));
            }
        }
        reasons
    }

    /// Concise human-readable space line.
    pub fn space_summary(&self) -> String {
        let base = format!(
            "peak additional {} of {} available (capacity {}, {} of {} free inodes)",
            human_bytes(self.space.required_bytes),
            human_bytes(self.space.available_bytes),
            human_bytes(self.space.capacity_bytes),
            self.space.required_inodes,
            self.space.free_inodes
        );
        match self.space.shortage_summary() {
            Some(shortage) => format!("{base}; {shortage}"),
            None => base,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostKind {
    File,
    Directory,
    Symlink,
    Special,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
struct Scanned {
    path: String,
    kind: HostKind,
    origin: usize,
    overlay_root: PathBuf,
    host: Option<PathBuf>,
    link: Option<String>,
    mode: u16,
    mtime: Timespec,
    size: u64,
    sha256: Option<String>,
    elf: Option<ElfAnalysis>,
    invalid: Option<String>,
    conflict: Option<String>,
    override_note: Option<String>,
}

fn mtime_of(metadata: &fs::Metadata) -> Timespec {
    Timespec {
        sec: metadata.mtime(),
        nsec: u32::try_from(metadata.mtime_nsec()).unwrap_or(0) % 1_000_000_000,
    }
}

fn mode_of(metadata: &fs::Metadata) -> u16 {
    (metadata.mode() & 0o7777) as u16
}

fn validate_symlink_target(target: &str, target_path: &str) -> Result<(), String> {
    if target.is_empty() {
        return Err("empty symlink target".into());
    }
    if target.contains('\0') {
        return Err("symlink target contains NUL".into());
    }
    if target.len() > 1024 {
        return Err("symlink target is longer than 1024 bytes".into());
    }
    let mut depth = if target.starts_with('/') {
        0usize
    } else {
        target_path
            .trim_start_matches('/')
            .split('/')
            .count()
            .saturating_sub(1)
    };
    for component in target.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return Err("symlink target escapes the target filesystem".into());
                }
                depth -= 1;
            }
            _ => depth += 1,
        }
    }
    Ok(())
}

fn scan_file(
    host: &Path,
    metadata: &fs::Metadata,
    path: &str,
) -> Result<(u64, String, Option<ElfAnalysis>, Option<String>), String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(host)
        .map_err(|error| format!("open overlay file: {error}"))?;
    let opened = file
        .metadata()
        .map_err(|error| format!("stat overlay file: {error}"))?;
    if !opened.is_file() {
        return Err("overlay entry changed into a non-regular file".into());
    }
    let declared_size = opened.len();
    let keep_all = declared_size <= MAX_ELF_ANALYSIS_BYTES;
    let mut full = if keep_all {
        Vec::with_capacity(declared_size as usize)
    } else {
        Vec::new()
    };
    let mut prefix = Vec::with_capacity(MAX_PREFIX);
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("read overlay file: {error}"))?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        hasher.update(chunk);
        total += read as u64;
        if keep_all {
            full.extend_from_slice(chunk);
        }
        if prefix.len() < MAX_PREFIX {
            let take = (MAX_PREFIX - prefix.len()).min(chunk.len());
            prefix.extend_from_slice(&chunk[..take]);
        }
    }
    if total != declared_size {
        return Err("overlay file changed while reading".into());
    }
    let _ = metadata;
    let mut warning = None;
    let elf = if is_elf(&prefix) {
        if keep_all {
            match analyze_elf(&full) {
                Ok(analysis) => {
                    warning = analysis.warning.clone();
                    Some(analysis)
                }
                Err(reason) => {
                    return Err(format!("invalid ELF file {path}: {reason}"));
                }
            }
        } else {
            match parse_arch(&prefix) {
                Ok(arch) => {
                    warning = Some(
                        "ELF larger than 64 MiB; dependency scan skipped (header validated)".into(),
                    );
                    Some(ElfAnalysis {
                        arch,
                        ..ElfAnalysis::default()
                    })
                }
                Err(reason) => return Err(format!("invalid ELF file {path}: {reason}")),
            }
        }
    } else {
        None
    };
    Ok((total, format!("{:x}", hasher.finalize()), elf, warning))
}

fn walk_overlay(
    overlay_root: &Path,
    current: &Path,
    relative: &str,
    origin: usize,
    out: &mut Vec<Scanned>,
) -> Result<()> {
    let mut entries: Vec<(Vec<u8>, std::ffi::OsString)> = Vec::new();
    for entry in
        fs::read_dir(current).with_context(|| format!("read overlay {}", current.display()))?
    {
        let entry =
            entry.with_context(|| format!("read overlay entry in {}", current.display()))?;
        entries.push((entry.file_name().as_bytes().to_vec(), entry.file_name()));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    for (_, name) in entries {
        let name_text = match name.to_str() {
            Some(text) => text.to_owned(),
            None => {
                let lossy = name.to_string_lossy().into_owned();
                let rel = if relative.is_empty() {
                    lossy
                } else {
                    format!("{relative}/{lossy}")
                };
                out.push(Scanned {
                    path: format!("/{rel}"),
                    kind: HostKind::Special,
                    origin,
                    overlay_root: overlay_root.to_path_buf(),
                    host: None,
                    link: None,
                    mode: 0,
                    mtime: Timespec::default(),
                    size: 0,
                    sha256: None,
                    elf: None,
                    invalid: Some("overlay filename is not valid UTF-8".into()),
                    conflict: None,
                    override_note: None,
                });
                continue;
            }
        };
        let rel = if relative.is_empty() {
            name_text.clone()
        } else {
            format!("{relative}/{name_text}")
        };
        if relative.is_empty() && name_text == OVERLAY_MANIFEST_FILENAME {
            continue;
        }
        let target = normalize_target(&format!("/{rel}"))
            .map_err(|reason| anyhow::anyhow!("unsafe overlay path: {reason}"))?;
        if relative.is_empty()
            && matches!(
                name_text.as_str(),
                "bin" | "sbin" | "lib" | "lib64" | "libexec"
            )
        {
            bail!(
                "unsupported RavenBSD root path {target}: use /usr/bin, /usr/lib or /usr/libexec"
            );
        }
        let host = current.join(&name);
        let metadata = fs::symlink_metadata(&host)
            .with_context(|| format!("stat overlay entry {}", host.display()))?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            let mut scanned = Scanned {
                path: target.clone(),
                kind: HostKind::Symlink,
                origin,
                overlay_root: overlay_root.to_path_buf(),
                host: Some(host),
                link: None,
                mode: mode_of(&metadata),
                mtime: mtime_of(&metadata),
                size: 0,
                sha256: None,
                elf: None,
                invalid: None,
                conflict: None,
                override_note: None,
            };
            match fs::read_link(scanned.host.as_ref().unwrap()) {
                Ok(link) => match link.to_str() {
                    None => scanned.invalid = Some("symlink target is not valid UTF-8".into()),
                    Some(text) => {
                        if let Err(reason) = validate_symlink_target(text, &target) {
                            scanned.invalid = Some(reason);
                        } else {
                            scanned.link = Some(text.to_owned());
                            scanned.size = text.len() as u64;
                        }
                    }
                },
                Err(error) => scanned.invalid = Some(format!("readlink failed: {error}")),
            }
            out.push(scanned);
        } else if file_type.is_dir() {
            out.push(Scanned {
                path: target.clone(),
                kind: HostKind::Directory,
                origin,
                overlay_root: overlay_root.to_path_buf(),
                host: Some(host.clone()),
                link: None,
                mode: mode_of(&metadata),
                mtime: mtime_of(&metadata),
                size: 0,
                sha256: None,
                elf: None,
                invalid: None,
                conflict: None,
                override_note: None,
            });
            walk_overlay(overlay_root, &host, &rel, origin, out)?;
        } else if file_type.is_file() {
            let mut scanned = Scanned {
                path: target.clone(),
                kind: HostKind::File,
                origin,
                overlay_root: overlay_root.to_path_buf(),
                host: Some(host.clone()),
                link: None,
                mode: mode_of(&metadata),
                mtime: mtime_of(&metadata),
                size: 0,
                sha256: None,
                elf: None,
                invalid: None,
                conflict: None,
                override_note: None,
            };
            match scan_file(&host, &metadata, &target) {
                Ok((size, sha, elf, warning)) => {
                    scanned.size = size;
                    scanned.sha256 = Some(sha);
                    scanned.elf = elf;
                    if let Some(warning) = warning {
                        // Store as a per-entry invalid? Warnings are collected later.
                        scanned.override_note = Some(format!("warning: {warning}"));
                    }
                }
                Err(reason) => scanned.invalid = Some(reason),
            }
            out.push(scanned);
        } else {
            let reason = if file_type.is_fifo() {
                "unsupported FIFO special file"
            } else if file_type.is_socket() {
                "unsupported socket special file"
            } else if file_type.is_block_device() {
                "unsupported block device special file"
            } else if file_type.is_char_device() {
                "unsupported character device special file"
            } else {
                "unsupported special file"
            };
            out.push(Scanned {
                path: target,
                kind: HostKind::Special,
                origin,
                overlay_root: overlay_root.to_path_buf(),
                host: Some(host),
                link: None,
                mode: 0,
                mtime: Timespec::default(),
                size: 0,
                sha256: None,
                elf: None,
                invalid: Some(reason.into()),
                conflict: None,
                override_note: None,
            });
        }
    }
    Ok(())
}

fn scan_overlay_with_manifest(
    root: &Path,
    origin: usize,
) -> Result<(Vec<Scanned>, Option<OverlayManifest>)> {
    let metadata = fs::symlink_metadata(root)
        .with_context(|| format!("overlay directory not accessible: {}", root.display()))?;
    if metadata.file_type().is_symlink() {
        bail!("overlay directory may not be a symlink: {}", root.display());
    }
    ensure!(
        metadata.is_dir(),
        "overlay path is not a directory: {}",
        root.display()
    );
    let manifest = load_overlay_manifest(root)?;
    let mut out = Vec::new();
    walk_overlay(root, root, "", origin, &mut out)?;
    Ok((out, manifest))
}

#[cfg(test)]
fn scan_overlay(root: &Path, origin: usize) -> Result<Vec<Scanned>> {
    Ok(scan_overlay_with_manifest(root, origin)?.0)
}

/// Derive the target ELF architecture from regular ELF files in the image.
pub fn detect_image_arch(base: &OpenedImage) -> Result<(Option<ElfArch>, Option<String>), String> {
    let mut fs = base.base_fs()?;
    Ok(derive_target_arch(&mut fs))
}

fn derive_target_arch(fs: &mut BaseFs) -> (Option<ElfArch>, Option<String>) {
    let mut candidates: Vec<String> = vec!["/usr/bin/sh".into()];
    for directory in ["/usr/bin", "/usr/libexec", "/usr/lib"] {
        if let Ok(names) = fs.read_dir(directory) {
            for name in names.into_iter().take(256) {
                candidates.push(format!("{directory}/{name}"));
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut attempts = 0usize;
    for path in candidates {
        if !seen.insert(path.clone()) {
            continue;
        }
        attempts += 1;
        if attempts > 512 {
            break;
        }
        let Ok(BaseEntry::Present(attr)) = fs.lstat(&path) else {
            continue;
        };
        if attr.kind != ufs_core::FileType::Regular {
            continue;
        }
        let Ok(prefix) = fs.read_prefix(&attr, MAX_PREFIX) else {
            continue;
        };
        if is_elf(&prefix)
            && let Ok(arch) = parse_arch(&prefix)
        {
            return (Some(arch), Some(path));
        }
    }
    (None, None)
}

fn round_up(value: u64, align: u64) -> u64 {
    let align = align.max(1);
    let rem = value % align;
    if rem == 0 {
        value
    } else {
        value.saturating_add(align - rem)
    }
}

fn target_of_mutation(mutation: &Mutation) -> &str {
    match mutation {
        Mutation::Mkdir { target, .. }
        | Mutation::PutFile { target, .. }
        | Mutation::Symlink { target, .. }
        | Mutation::Unlink { target, .. }
        | Mutation::Rmdir { target, .. } => target,
    }
}

fn parent_candidates(path: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = path;
    while let Some(index) = current.rfind('/') {
        if index == 0 {
            break;
        }
        current = &current[..index];
        result.push(current.to_owned());
    }
    result
}

fn path_is_descendant(ancestor: &str, path: &str) -> bool {
    path != ancestor
        && (ancestor == "/"
            || path
                .strip_prefix(ancestor)
                .is_some_and(|rest| rest.starts_with('/')))
}

fn entry_kind_of(host: HostKind) -> EntryKind {
    match host {
        HostKind::File => EntryKind::File,
        HostKind::Directory => EntryKind::Directory,
        HostKind::Symlink => EntryKind::Symlink,
        HostKind::Special => EntryKind::Special,
    }
}

fn split_parent(target: &str) -> Result<(String, String), String> {
    if !target.starts_with('/') || target == "/" {
        return Err(format!("invalid target path: {target}"));
    }
    let Some(index) = target.rfind('/') else {
        return Err(format!("invalid target path: {target}"));
    };
    let parent = if index == 0 {
        "/".to_owned()
    } else {
        target[..index].to_owned()
    };
    let name = target[index + 1..].to_owned();
    if name.is_empty() || name == "." || name == ".." {
        return Err(format!("invalid target path: {target}"));
    }
    Ok((parent, name))
}

fn dirent_size(name_len: usize) -> u64 {
    8 + ((name_len + 1 + 3) & !3) as u64
}

struct OverlayLayer {
    index: usize,
    root: PathBuf,
    entries: Vec<Scanned>,
    manifest: OverlayManifest,
}

#[derive(Clone)]
struct BlockedRecord {
    kind: ChangeKind,
    entry: EntryKind,
    size: u64,
    overlay_index: Option<usize>,
    overlay_root: Option<PathBuf>,
    reason: Option<String>,
    note: Option<String>,
}

struct NoopRecord {
    entry: EntryKind,
    overlay_index: Option<usize>,
    overlay_root: Option<PathBuf>,
    reason: String,
}

fn scan_layers(overlays: &[PathBuf]) -> Result<Vec<OverlayLayer>> {
    let mut layers = Vec::with_capacity(overlays.len());
    for (index, root) in overlays.iter().enumerate() {
        let (mut entries, manifest) = scan_overlay_with_manifest(root, index)?;
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        layers.push(OverlayLayer {
            index: index + 1,
            root: root.clone(),
            entries,
            manifest: manifest.unwrap_or_default(),
        });
    }
    Ok(layers)
}

fn collapse_removal_declarations(layer: &OverlayLayer) -> Vec<(String, RemovalKind, EntryKind)> {
    let mut directories: Vec<String> = layer.manifest.remove.directories.clone();
    directories.sort();
    let mut kept_directories: Vec<String> = Vec::new();
    for directory in directories {
        if kept_directories
            .iter()
            .any(|kept| path_is_descendant(kept, &directory))
        {
            continue;
        }
        kept_directories.push(directory);
    }
    let mut declarations: Vec<(String, RemovalKind, EntryKind)> = Vec::new();
    for directory in &kept_directories {
        declarations.push((
            directory.clone(),
            RemovalKind::Directory,
            EntryKind::Directory,
        ));
    }
    for file in &layer.manifest.remove.files {
        if kept_directories
            .iter()
            .any(|directory| path_is_descendant(directory, file))
        {
            continue;
        }
        declarations.push((file.clone(), RemovalKind::File, EntryKind::File));
    }
    declarations.sort_by(|left, right| left.0.cmp(&right.0));
    declarations
}

fn metadata_for_scanned(entry: &Scanned, kind: EntryKind, fragment: u64) -> EntryMetadata {
    let (size, blocks) = match kind {
        EntryKind::File => (entry.size, round_up(entry.size, fragment) / 512),
        EntryKind::Symlink => {
            let link_len = entry
                .link
                .as_ref()
                .map_or(entry.size, |link| link.len() as u64);
            let bytes = if link_len > 120 {
                round_up(link_len, fragment)
            } else {
                0
            };
            (link_len, bytes / 512)
        }
        EntryKind::Directory => (512, round_up(512, fragment) / 512),
        EntryKind::Special => (0, 0),
    };
    EntryMetadata {
        mode: entry.mode,
        uid: ROOT_UID,
        gid: ROOT_GID,
        mtime: entry.mtime,
        size,
        ino: None,
        nlink: 1,
        blocks,
    }
}

struct Planner<'a, 'b> {
    tree: EffectiveTree<&'a mut BaseFs>,
    fragment: u64,
    target_arch: Option<ElfArch>,
    warnings: Vec<String>,
    mutations: Vec<Mutation>,
    affected: BTreeSet<String>,
    blocked: BTreeMap<String, BlockedRecord>,
    noops: BTreeMap<String, NoopRecord>,
    notes: BTreeMap<String, String>,
    _marker: std::marker::PhantomData<&'b OpenedImage>,
}

impl<'a, 'b> Planner<'a, 'b> {
    fn new(fs: &'a mut BaseFs, root_fs: &RootFsInfo, target_arch: Option<ElfArch>) -> Self {
        Self {
            tree: EffectiveTree::new(fs),
            fragment: u64::from(root_fs.fragment_size.max(512)),
            target_arch,
            warnings: Vec::new(),
            mutations: Vec::new(),
            affected: BTreeSet::new(),
            blocked: BTreeMap::new(),
            noops: BTreeMap::new(),
            notes: BTreeMap::new(),
            _marker: std::marker::PhantomData,
        }
    }

    fn base_lookup(&mut self, path: &str) -> Result<Option<SourceEntry>, TreeError> {
        self.tree
            .source_mut()
            .lstat(path)
            .map_err(TreeError::Source)
    }

    #[allow(clippy::too_many_arguments)]
    fn block_path(
        &mut self,
        path: &str,
        kind: ChangeKind,
        entry: EntryKind,
        size: u64,
        origin: Option<&EntryOrigin>,
        reason: String,
        note: Option<String>,
    ) {
        let (overlay_index, overlay_root) = match origin {
            Some(origin) => (origin.overlay_index(), origin.overlay_root()),
            None => (None, None),
        };
        self.blocked.insert(
            path.to_owned(),
            BlockedRecord {
                kind,
                entry,
                size,
                overlay_index,
                overlay_root,
                reason: Some(reason),
                note,
            },
        );
        self.affected.insert(path.to_owned());
    }

    fn cancel_additions(&mut self, path: &str) {
        self.mutations
            .retain(|mutation| target_of_mutation(mutation) != path);
        self.notes.remove(path);
    }

    fn special_in_subtree(
        &mut self,
        path: &str,
        kind: RemovalKind,
    ) -> Result<Option<String>, TreeError> {
        if kind == RemovalKind::File {
            return Ok(None);
        }
        let normalized = normalize_target(path).map_err(TreeError::InvalidPath)?;
        let node = self.tree.lookup_node(&normalized)?;
        let is_directory = matches!(&node, Some(EffectiveNode::Present(entry)) if entry.kind == EntryKind::Directory);
        if !is_directory {
            return Ok(None);
        }
        for entry in self.tree.subtree(&normalized, None)? {
            if entry.kind == EntryKind::Special {
                return Ok(Some(entry.path));
            }
        }
        Ok(None)
    }

    fn apply_removal(
        &mut self,
        path: &str,
        kind: RemovalKind,
        hint: EntryKind,
        origin: EntryOrigin,
        reason: String,
    ) -> Result<(), TreeError> {
        let normalized = normalize_target(path).map_err(TreeError::InvalidPath)?;
        if let Some(child) = self.special_in_subtree(&normalized, kind)? {
            self.block_path(
                &normalized,
                ChangeKind::Conflicting,
                hint,
                0,
                Some(&origin),
                format!("unsupported special file cannot be removed: {child}"),
                None,
            );
            return Ok(());
        }
        let outcome =
            match self
                .tree
                .remove_path(&normalized, kind, origin.clone(), Some(reason), None)
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.block_path(
                        &normalized,
                        ChangeKind::Conflicting,
                        hint,
                        0,
                        Some(&origin),
                        format!("removal target cannot be traversed safely: {error}"),
                        None,
                    );
                    return Ok(());
                }
            };
        if let Some(conflict) = outcome.conflict {
            self.block_path(
                &outcome.path,
                ChangeKind::Conflicting,
                hint,
                0,
                Some(&origin),
                conflict,
                None,
            );
            return Ok(());
        }
        if outcome.no_op {
            self.noops
                .entry(outcome.path.clone())
                .or_insert_with(|| NoopRecord {
                    entry: hint,
                    overlay_index: origin.overlay_index(),
                    overlay_root: origin.overlay_root(),
                    reason: "removal target is already absent from the effective tree".into(),
                });
            self.affected.insert(outcome.path);
            return Ok(());
        }
        for record in outcome.entries {
            self.affected.insert(record.path.clone());
            if record.cancelled_addition {
                self.cancel_additions(&record.path);
                continue;
            }
            let mutation = match record.kind {
                EntryKind::File => Mutation::Unlink {
                    target: record.path,
                    expected: ufs_core::FileType::Regular,
                },
                EntryKind::Symlink => Mutation::Unlink {
                    target: record.path,
                    expected: ufs_core::FileType::Symlink,
                },
                EntryKind::Directory => Mutation::Rmdir {
                    target: record.path,
                    expected: ufs_core::FileType::Directory,
                },
                EntryKind::Special => continue,
            };
            self.mutations.push(mutation);
        }
        Ok(())
    }

    fn apply_layer_removals(&mut self, layer: &OverlayLayer) -> Result<(), TreeError> {
        let origin = EntryOrigin::Overlay {
            index: layer.index,
            root: layer.root.clone(),
        };
        for (path, kind, hint) in collapse_removal_declarations(layer) {
            let reason = format!("removed by overlay #{} manifest", layer.index);
            self.apply_removal(&path, kind, hint, origin.clone(), reason)?;
        }
        Ok(())
    }

    fn current_matches_scanned(&self, current: &EffectiveEntry, scanned: &Scanned) -> bool {
        match current.kind {
            EntryKind::Directory => scanned.kind == HostKind::Directory,
            EntryKind::File => {
                scanned.kind == HostKind::File
                    && current.metadata.size == scanned.size
                    && current.metadata.mode == scanned.mode
                    && current.metadata.uid == ROOT_UID
                    && current.metadata.gid == ROOT_GID
                    && current.sha256.is_some()
                    && current.sha256 == scanned.sha256
            }
            EntryKind::Symlink => {
                scanned.kind == HostKind::Symlink
                    && current.link == scanned.link
                    && current.metadata.uid == ROOT_UID
                    && current.metadata.gid == ROOT_GID
            }
            EntryKind::Special => false,
        }
    }

    fn apply_layer_entries(&mut self, layer: &OverlayLayer) -> Result<(), TreeError> {
        let origin = EntryOrigin::Overlay {
            index: layer.index,
            root: layer.root.clone(),
        };
        for scanned in &layer.entries {
            let path = scanned.path.clone();
            let host_kind = entry_kind_of(scanned.kind);
            if let Some(reason) = &scanned.invalid {
                self.block_path(
                    &path,
                    ChangeKind::Invalid,
                    host_kind,
                    scanned.size,
                    Some(&origin),
                    reason.clone(),
                    scanned.override_note.clone(),
                );
                continue;
            }
            if let Some(parent) = parent_candidates(&path).into_iter().find(|parent| {
                self.blocked
                    .get(parent)
                    .is_some_and(|record| record.kind.blocks())
            }) {
                let parent_record = self.blocked.get(&parent).cloned();
                let (kind, reason) = parent_record
                    .map(|record| {
                        (
                            record.kind,
                            format!(
                                "parent {parent} is already {}",
                                record.kind.label().to_lowercase()
                            ),
                        )
                    })
                    .unwrap_or((
                        ChangeKind::Conflicting,
                        format!("parent {parent} is blocked"),
                    ));
                self.block_path(
                    &path,
                    kind,
                    host_kind,
                    scanned.size,
                    Some(&origin),
                    reason,
                    scanned.override_note.clone(),
                );
                continue;
            }
            if let Some(analysis) = &scanned.elf
                && let Some(target) = self.target_arch
                && analysis.arch != target
            {
                self.block_path(
                    &path,
                    ChangeKind::Invalid,
                    host_kind,
                    scanned.size,
                    Some(&origin),
                    format!(
                        "ELF architecture mismatch: binary is {}, target is {}",
                        analysis.arch, target
                    ),
                    scanned.override_note.clone(),
                );
                continue;
            }
            let previous_node = match self.tree.lookup_node(&path) {
                Ok(node) => node,
                Err(error) => {
                    self.block_path(
                        &path,
                        ChangeKind::Conflicting,
                        host_kind,
                        scanned.size,
                        Some(&origin),
                        format!("effective path cannot be traversed safely: {error}"),
                        scanned.override_note.clone(),
                    );
                    continue;
                }
            };
            let current = match &previous_node {
                Some(EffectiveNode::Present(entry)) => Some(entry.clone()),
                Some(EffectiveNode::Deleted(_)) | None => None,
            };
            let base = match self.base_lookup(&path) {
                Ok(entry) => entry,
                Err(error) => {
                    self.block_path(
                        &path,
                        ChangeKind::Conflicting,
                        host_kind,
                        scanned.size,
                        Some(&origin),
                        format!("base path cannot be traversed safely: {error}"),
                        scanned.override_note.clone(),
                    );
                    continue;
                }
            };
            if let Some(current_entry) = &current {
                let incompatible = matches!(current_entry.kind, EntryKind::Special)
                    || matches!(host_kind, EntryKind::Special)
                    || (current_entry.kind == EntryKind::Directory)
                        != (host_kind == EntryKind::Directory);
                if incompatible {
                    let reason = match &current_entry.origin {
                        EntryOrigin::Overlay {
                            index: previous_index,
                            ..
                        } => format!(
                            "conflicting entry types between overlay #{previous_index} and overlay #{}",
                            layer.index
                        ),
                        _ => match host_kind {
                            EntryKind::Directory => format!(
                                "base {} exists where overlay has a directory",
                                current_entry.kind.label()
                            ),
                            EntryKind::File => format!(
                                "base {} cannot be replaced by a regular file",
                                current_entry.kind.label()
                            ),
                            EntryKind::Symlink => {
                                if current_entry.kind == EntryKind::Directory {
                                    "base directory cannot be replaced by a symbolic link".into()
                                } else {
                                    format!(
                                        "base {} cannot be replaced by a symbolic link",
                                        current_entry.kind.label()
                                    )
                                }
                            }
                            EntryKind::Special => "unsupported special file".into(),
                        },
                    };
                    self.block_path(
                        &path,
                        ChangeKind::Conflicting,
                        host_kind,
                        scanned.size,
                        Some(&origin),
                        reason,
                        None,
                    );
                    continue;
                }
            }
            let pending = match &base {
                None => PendingState::Added,
                Some(source_entry) => match (source_entry.kind, host_kind) {
                    (EntryKind::Directory, EntryKind::Directory) => PendingState::Unchanged,
                    (EntryKind::File, EntryKind::File) => {
                        let same_hash = match self.tree.source_mut().hash_regular(&path) {
                            Ok(hash) => {
                                source_entry.metadata.size == scanned.size && hash == scanned.sha256
                            }
                            Err(error) => {
                                self.block_path(
                                    &path,
                                    ChangeKind::Conflicting,
                                    host_kind,
                                    scanned.size,
                                    Some(&origin),
                                    format!("base file cannot be read safely: {error}"),
                                    scanned.override_note.clone(),
                                );
                                continue;
                            }
                        };
                        let same_meta = source_entry.metadata.mode == scanned.mode
                            && source_entry.metadata.uid == ROOT_UID
                            && source_entry.metadata.gid == ROOT_GID;
                        if same_hash && same_meta {
                            PendingState::Unchanged
                        } else {
                            PendingState::Replaced
                        }
                    }
                    (EntryKind::Symlink, EntryKind::Symlink) => {
                        let current_link = match self.tree.source_mut().read_link(&path) {
                            Ok(link) => link,
                            Err(reason) => {
                                self.block_path(
                                    &path,
                                    ChangeKind::Conflicting,
                                    host_kind,
                                    scanned.size,
                                    Some(&origin),
                                    format!("base symlink cannot be read safely: {reason}"),
                                    scanned.override_note.clone(),
                                );
                                continue;
                            }
                        };
                        if current_link == scanned.link.clone().unwrap_or_default()
                            && source_entry.metadata.uid == ROOT_UID
                            && source_entry.metadata.gid == ROOT_GID
                        {
                            PendingState::Unchanged
                        } else {
                            PendingState::Replaced
                        }
                    }
                    _ => PendingState::Replaced,
                },
            };
            let metadata = metadata_for_scanned(scanned, host_kind, self.fragment);
            let mut entry = EffectiveEntry {
                path: path.clone(),
                kind: host_kind,
                origin: origin.clone(),
                metadata,
                pending,
                prior: current.as_ref().map(|entry| Box::new(entry.clone())),
                host: scanned.host.clone(),
                link: scanned.link.clone(),
                sha256: scanned.sha256.clone(),
                elf: scanned.elf.clone(),
                reason: None,
            };
            let mut note = None;
            if let Some(current_entry) = &current
                && let EntryOrigin::Overlay {
                    index: previous_index,
                    ..
                } = &current_entry.origin
                && *previous_index != layer.index
            {
                note = Some(format!("ordered override of overlay #{previous_index}"));
                if current_entry.kind == EntryKind::File && host_kind == EntryKind::File {
                    self.warnings.push(format!(
                        "{path}: overridden by later overlay #{}",
                        layer.index
                    ));
                }
            }
            match host_kind {
                EntryKind::Directory => {
                    if let Some(current_entry) = &current {
                        if current_entry.kind == EntryKind::Directory {
                            entry.metadata = current_entry.metadata.clone();
                            if current_entry.origin != EntryOrigin::Base
                                && current_entry.pending == PendingState::Added
                            {
                                // An already created directory keeps its first created metadata.
                                entry.metadata = current_entry.metadata.clone();
                            }
                        }
                    } else {
                        self.mutations.push(Mutation::Mkdir {
                            target: path.clone(),
                            mode: scanned.mode,
                            uid: ROOT_UID,
                            gid: ROOT_GID,
                            mtime: scanned.mtime,
                        });
                    }
                }
                EntryKind::File => {
                    let same_current = current.as_ref().is_some_and(|current_entry| {
                        self.current_matches_scanned(current_entry, scanned)
                    });
                    if !same_current {
                        self.mutations.push(Mutation::PutFile {
                            target: path.clone(),
                            host: scanned.host.clone().ok_or_else(|| {
                                TreeError::Unsupported("scanned file has no host path".into())
                            })?,
                            mode: scanned.mode,
                            uid: ROOT_UID,
                            gid: ROOT_GID,
                            mtime: scanned.mtime,
                            expected_size: scanned.size,
                            expected_sha256: scanned.sha256.clone().ok_or_else(|| {
                                TreeError::Unsupported("scanned file has no hash".into())
                            })?,
                        });
                    }
                }
                EntryKind::Symlink => {
                    let same_current = current.as_ref().is_some_and(|current_entry| {
                        self.current_matches_scanned(current_entry, scanned)
                    });
                    if !same_current {
                        self.mutations.push(Mutation::Symlink {
                            target: path.clone(),
                            link: scanned.link.clone().ok_or_else(|| {
                                TreeError::Unsupported("scanned symlink has no target".into())
                            })?,
                            uid: ROOT_UID,
                            gid: ROOT_GID,
                            mtime: scanned.mtime,
                        });
                    }
                }
                EntryKind::Special => {
                    self.block_path(
                        &path,
                        ChangeKind::Invalid,
                        EntryKind::Special,
                        0,
                        Some(&origin),
                        "unsupported special file".into(),
                        scanned.override_note.clone(),
                    );
                    continue;
                }
            }
            entry.host = scanned.host.clone();
            entry.link = scanned.link.clone();
            entry.sha256 = scanned.sha256.clone();
            entry.elf = scanned.elf.clone();
            self.tree.put_entry(entry)?;
            self.blocked.remove(&path);
            self.affected.insert(path.clone());
            match note {
                Some(note) => {
                    self.notes.insert(path, note);
                }
                None => {
                    self.notes.remove(&path);
                }
            }
        }
        Ok(())
    }

    fn apply_interactive_deletions(&mut self, intents: &[String]) -> Result<(), TreeError> {
        const LEGACY_ROOTS: [&str; 5] = ["bin", "sbin", "lib", "lib64", "libexec"];
        let mut unique = BTreeSet::new();
        for raw in intents {
            let normalized = match normalize_target(raw) {
                Ok(path) => path,
                Err(reason) => {
                    self.block_path(
                        raw,
                        ChangeKind::Invalid,
                        EntryKind::File,
                        0,
                        None,
                        format!("invalid deletion target {raw:?}: {reason}"),
                        None,
                    );
                    continue;
                }
            };
            if normalized == "/" {
                self.block_path(
                    "/",
                    ChangeKind::Invalid,
                    EntryKind::Directory,
                    0,
                    None,
                    "deletion target may not be the filesystem root".into(),
                    None,
                );
                continue;
            }
            let first = normalized
                .trim_start_matches('/')
                .split('/')
                .next()
                .unwrap_or("");
            if LEGACY_ROOTS.contains(&first) {
                self.block_path(
                    &normalized,
                    ChangeKind::Invalid,
                    EntryKind::File,
                    0,
                    None,
                    format!("deletion target attempts to modify obsolete root layout /{first}"),
                    None,
                );
                continue;
            }
            unique.insert(normalized);
        }
        let mut selected_directories: Vec<String> = Vec::new();
        for path in unique {
            if selected_directories
                .iter()
                .any(|directory| path_is_descendant(directory, &path))
            {
                continue;
            }
            let node = match self.tree.lookup_node(&path) {
                Ok(node) => node,
                Err(error) => {
                    self.block_path(
                        &path,
                        ChangeKind::Conflicting,
                        EntryKind::File,
                        0,
                        None,
                        format!("removal target cannot be traversed safely: {error}"),
                        None,
                    );
                    continue;
                }
            };
            let hint = match &node {
                Some(EffectiveNode::Present(entry)) => entry.kind,
                _ => EntryKind::File,
            };
            if matches!(&node, Some(EffectiveNode::Present(entry)) if entry.kind == EntryKind::Directory)
            {
                selected_directories.push(path.clone());
            }
            self.apply_removal(
                &path,
                RemovalKind::Any,
                hint,
                EntryOrigin::Interactive,
                "deleted by interactive intent".into(),
            )?;
        }
        Ok(())
    }

    fn build_changes(&mut self) -> Result<Vec<Change>, TreeError> {
        let affected: Vec<String> = self.affected.iter().cloned().collect();
        let mut changes = Vec::new();
        for path in affected {
            if let Some(record) = self.blocked.get(&path).cloned() {
                changes.push(Change {
                    path,
                    kind: record.kind,
                    entry: record.entry,
                    size: record.size,
                    overlay_index: record.overlay_index,
                    overlay_root: record.overlay_root,
                    reason: record.reason,
                    note: record.note,
                    before: None,
                });
                continue;
            }
            let node = if let Some(tombstone) = self.tree.tombstone(&path) {
                Some(EffectiveNode::Deleted(tombstone))
            } else {
                match self.tree.lookup_node(&path) {
                    Ok(node) => node,
                    Err(error) => {
                        changes.push(Change {
                            path,
                            kind: ChangeKind::Conflicting,
                            entry: EntryKind::File,
                            size: 0,
                            overlay_index: None,
                            overlay_root: None,
                            reason: Some(format!(
                                "effective path cannot be traversed safely: {error}"
                            )),
                            note: None,
                            before: None,
                        });
                        continue;
                    }
                }
            };
            match node {
                Some(EffectiveNode::Present(entry)) => {
                    let base = self.base_lookup(&path)?;
                    let before = base.as_ref().map(|source| {
                        EntryAttributes::from_metadata(source.kind, &source.metadata)
                    });
                    let kind = match entry.pending {
                        PendingState::Added => ChangeKind::Added,
                        PendingState::Replaced => ChangeKind::Replaced,
                        PendingState::Unchanged => ChangeKind::Unchanged,
                        PendingState::Deleted => ChangeKind::Deleted,
                    };
                    let size = if entry.kind == EntryKind::Directory {
                        0
                    } else {
                        entry.metadata.size
                    };
                    changes.push(Change {
                        path: path.clone(),
                        kind,
                        entry: entry.kind,
                        size,
                        overlay_index: entry.origin.overlay_index(),
                        overlay_root: entry.origin.overlay_root(),
                        reason: None,
                        note: self.notes.get(&path).cloned(),
                        before: if kind == ChangeKind::Added {
                            None
                        } else {
                            before
                        },
                    });
                }
                Some(EffectiveNode::Deleted(tombstone)) => {
                    if tombstone.cancelled_addition {
                        if let Some(noop) = self.noops.get(&path) {
                            changes.push(Change {
                                path,
                                kind: ChangeKind::Unchanged,
                                entry: noop.entry,
                                size: 0,
                                overlay_index: noop.overlay_index,
                                overlay_root: noop.overlay_root.clone(),
                                reason: Some(noop.reason.clone()),
                                note: None,
                                before: None,
                            });
                        }
                        continue;
                    }
                    let base = self.base_lookup(&path)?;
                    let (entry_kind, size, before) = match base {
                        Some(source) => {
                            let attrs =
                                EntryAttributes::from_metadata(source.kind, &source.metadata);
                            let size = if source.kind == EntryKind::Directory {
                                0
                            } else {
                                source.metadata.size
                            };
                            (source.kind, size, Some(attrs))
                        }
                        None => {
                            let attrs =
                                EntryAttributes::from_metadata(tombstone.kind, &tombstone.metadata);
                            let size = if tombstone.kind == EntryKind::Directory {
                                0
                            } else {
                                tombstone.metadata.size
                            };
                            (tombstone.kind, size, Some(attrs))
                        }
                    };
                    let (overlay_index, overlay_root) = match &tombstone.removed_by {
                        EntryOrigin::Overlay { index, root } => (Some(*index), Some(root.clone())),
                        _ => (None, None),
                    };
                    changes.push(Change {
                        path,
                        kind: ChangeKind::Deleted,
                        entry: entry_kind,
                        size,
                        overlay_index,
                        overlay_root,
                        reason: tombstone
                            .reason
                            .clone()
                            .or_else(|| Some("removed from the effective guest filesystem".into())),
                        note: None,
                        before,
                    });
                }
                None => {
                    if let Some(noop) = self.noops.get(&path) {
                        changes.push(Change {
                            path,
                            kind: ChangeKind::Unchanged,
                            entry: noop.entry,
                            size: 0,
                            overlay_index: noop.overlay_index,
                            overlay_root: noop.overlay_root.clone(),
                            reason: Some(noop.reason.clone()),
                            note: None,
                            before: None,
                        });
                    }
                }
            }
        }
        changes.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(changes)
    }

    fn final_elfs(&mut self) -> Result<Vec<(String, ElfAnalysis)>, TreeError> {
        let affected: Vec<String> = self.affected.iter().cloned().collect();
        let mut elfs = Vec::new();
        for path in affected {
            let Some(entry) = self.tree.lookup(&path)? else {
                continue;
            };
            if entry.kind == EntryKind::File
                && let Some(analysis) = entry.elf
            {
                if let Some(warning) = &analysis.warning {
                    self.warnings.push(format!("{path}: {warning}"));
                }
                elfs.push((path, analysis));
            }
        }
        Ok(elfs)
    }

    fn effective_exists(&mut self, path: &str) -> bool {
        matches!(self.tree.lookup(path), Ok(Some(_)))
    }

    fn dependency_warnings(&mut self, elfs: &[(String, ElfAnalysis)]) -> Vec<String> {
        let mut missing_libraries = Vec::new();
        let search_dirs = ["/usr/lib", "/usr/local/lib"];
        for (elf_path, analysis) in elfs {
            for needed in &analysis.needed {
                let found = if needed.contains('/') {
                    let candidate = if needed.starts_with('/') {
                        normalize_target(needed).ok()
                    } else {
                        let parent = elf_path
                            .rsplit_once('/')
                            .map(|(directory, _)| directory)
                            .unwrap_or("");
                        normalize_target(&format!("{parent}/{needed}")).ok()
                    };
                    candidate.is_some_and(|path| self.effective_exists(&path))
                } else {
                    search_dirs.iter().any(|directory| {
                        let candidate = format!("{directory}/{needed}");
                        self.effective_exists(&candidate)
                    })
                };
                if !found {
                    missing_libraries.push(format!("{elf_path}: missing dynamic library {needed}"));
                }
            }
        }
        missing_libraries
    }
}

struct TrackedEntry {
    kind: EntryKind,
    ino: u64,
    size: u64,
}

struct TrackedInode {
    nlink: u32,
    blocks: u64,
    kind: EntryKind,
}

struct DirUsage {
    size: u64,
    used: u64,
    allocated: u64,
}

struct SpaceTracker<'a, S: GuestSource> {
    source: &'a mut S,
    fragment: u64,
    entries: BTreeMap<String, TrackedEntry>,
    inodes: BTreeMap<u64, TrackedInode>,
    dirs: BTreeMap<String, DirUsage>,
    removed: BTreeSet<String>,
    next_ino: u64,
    delta_bytes: i64,
    delta_inodes: i64,
    peak_bytes: i64,
    peak_inodes: i64,
}

impl<'a, S: GuestSource> SpaceTracker<'a, S> {
    fn new(source: &'a mut S, fragment: u64) -> Self {
        Self {
            source,
            fragment: fragment.max(512),
            entries: BTreeMap::new(),
            inodes: BTreeMap::new(),
            dirs: BTreeMap::new(),
            removed: BTreeSet::new(),
            next_ino: 1u64 << 40,
            delta_bytes: 0,
            delta_inodes: 0,
            peak_bytes: 0,
            peak_inodes: 0,
        }
    }

    fn alloc_ino(&mut self) -> u64 {
        let ino = self.next_ino;
        self.next_ino = self.next_ino.saturating_add(1);
        ino
    }

    fn charge_alloc(&mut self, bytes: u64, inodes: u64) {
        self.delta_bytes = self
            .delta_bytes
            .saturating_add(i64::try_from(bytes).unwrap_or(i64::MAX));
        self.peak_bytes = self.peak_bytes.max(self.delta_bytes);
        self.delta_inodes = self
            .delta_inodes
            .saturating_add(i64::try_from(inodes).unwrap_or(i64::MAX));
        self.peak_inodes = self.peak_inodes.max(self.delta_inodes);
    }

    fn release(&mut self, bytes: u64, inodes: u64) {
        self.delta_bytes = self
            .delta_bytes
            .saturating_sub(i64::try_from(bytes).unwrap_or(i64::MAX));
        self.delta_inodes = self
            .delta_inodes
            .saturating_sub(i64::try_from(inodes).unwrap_or(i64::MAX));
    }

    fn ensure_entry(&mut self, path: &str) -> Result<Option<TrackedEntry>, String> {
        if let Some(entry) = self.entries.get(path) {
            return Ok(Some(TrackedEntry {
                kind: entry.kind,
                ino: entry.ino,
                size: entry.size,
            }));
        }
        if self.removed.contains(path) {
            return Ok(None);
        }
        let Some(source_entry) = self.source.lstat(path)? else {
            return Ok(None);
        };
        let ino = match source_entry.metadata.ino {
            Some(ino) => ino,
            None => self.alloc_ino(),
        };
        let blocks = match source_entry.kind {
            EntryKind::Directory => {
                let size = source_entry.metadata.size.max(512);
                let rounded = round_up(size, self.fragment);
                source_entry
                    .metadata
                    .blocks
                    .saturating_mul(512)
                    .max(rounded)
            }
            _ => source_entry.metadata.blocks.saturating_mul(512),
        };
        let entry = TrackedEntry {
            kind: source_entry.kind,
            ino,
            size: source_entry.metadata.size,
        };
        self.entries.insert(path.to_owned(), entry);
        self.inodes.entry(ino).or_insert(TrackedInode {
            nlink: source_entry.metadata.nlink.max(1),
            blocks,
            kind: source_entry.kind,
        });
        Ok(Some(TrackedEntry {
            kind: source_entry.kind,
            ino,
            size: source_entry.metadata.size,
        }))
    }

    fn ensure_dir(&mut self, dir: &str) -> Result<(), String> {
        if self.dirs.contains_key(dir) {
            return Ok(());
        }
        let Some(entry) = self.ensure_entry(dir)? else {
            return Err(format!("directory {dir} does not exist"));
        };
        if entry.kind != EntryKind::Directory {
            return Err(format!("{dir} is not a directory"));
        }
        let mut size = entry.size.max(512);
        if !size.is_multiple_of(512) {
            size = round_up(size, 512);
        }
        let rounded = round_up(size, self.fragment);
        let allocated = self
            .inodes
            .get(&entry.ino)
            .map_or(rounded, |inode| inode.blocks.max(rounded));
        let mut used = 24u64;
        match self.source.read_dir(dir) {
            Ok(names) => {
                for name in names {
                    if !name.is_empty() && name != "." && name != ".." {
                        used = used.saturating_add(dirent_size(name.len()));
                    }
                }
            }
            Err(_) => {
                used = size;
            }
        }
        self.dirs.insert(
            dir.to_owned(),
            DirUsage {
                size,
                used,
                allocated,
            },
        );
        Ok(())
    }

    fn add_dirent(&mut self, parent: &str, name: &str) -> Result<(), String> {
        let need = dirent_size(name.len());
        let fragment = self.fragment;
        let mut extra = 0u64;
        {
            self.ensure_dir(parent)?;
            let dir = self
                .dirs
                .get_mut(parent)
                .ok_or_else(|| format!("directory {parent} is not tracked"))?;
            dir.used = dir.used.saturating_add(need);
            if dir.used > dir.size {
                dir.size = round_up(dir.used, 512);
            }
            let needed_alloc = round_up(dir.size, fragment);
            if needed_alloc > dir.allocated {
                extra = needed_alloc - dir.allocated;
                dir.allocated = needed_alloc;
            }
        }
        if extra > 0 {
            self.charge_alloc(extra, 0);
        }
        Ok(())
    }

    fn remove_dirent(&mut self, parent: &str, name: &str) -> Result<(), String> {
        let need = dirent_size(name.len());
        self.ensure_dir(parent)?;
        if let Some(dir) = self.dirs.get_mut(parent) {
            dir.used = dir.used.saturating_sub(need);
        }
        Ok(())
    }

    fn drop_link(&mut self, ino: u64) -> bool {
        let last = match self.inodes.get_mut(&ino) {
            Some(inode) => {
                if inode.kind == EntryKind::Directory {
                    false
                } else if inode.nlink > 1 {
                    inode.nlink -= 1;
                    false
                } else {
                    true
                }
            }
            None => false,
        };
        if last {
            self.inodes.remove(&ino);
        }
        last
    }

    fn apply(&mut self, mutation: &Mutation) -> Result<(), String> {
        match mutation {
            Mutation::Mkdir { target, .. } => {
                if let Some(old) = self.ensure_entry(target)? {
                    if old.kind == EntryKind::Directory {
                        return Ok(());
                    }
                    return Err(format!("{target} exists and is not a directory"));
                }
                let (parent, name) = split_parent(target)?;
                self.add_dirent(&parent, &name)?;
                let dir_alloc = round_up(512, self.fragment);
                let ino = self.alloc_ino();
                self.inodes.insert(
                    ino,
                    TrackedInode {
                        nlink: 2,
                        blocks: dir_alloc,
                        kind: EntryKind::Directory,
                    },
                );
                self.entries.insert(
                    target.clone(),
                    TrackedEntry {
                        kind: EntryKind::Directory,
                        ino,
                        size: 512,
                    },
                );
                self.removed.remove(target);
                self.dirs.insert(
                    target.clone(),
                    DirUsage {
                        size: 512,
                        used: 24,
                        allocated: dir_alloc,
                    },
                );
                self.charge_alloc(dir_alloc, 1);
            }
            Mutation::PutFile {
                target,
                expected_size,
                ..
            } => {
                let size = *expected_size;
                let new_blocks = round_up(size, self.fragment);
                if let Some(old) = self.ensure_entry(target)? {
                    match old.kind {
                        EntryKind::File => {
                            let old_blocks =
                                self.inodes.get(&old.ino).map_or(0, |inode| inode.blocks);
                            self.release(old_blocks, 0);
                            self.charge_alloc(new_blocks, 0);
                            if let Some(inode) = self.inodes.get_mut(&old.ino) {
                                inode.blocks = new_blocks;
                            }
                            if let Some(entry) = self.entries.get_mut(target) {
                                entry.size = size;
                            }
                        }
                        EntryKind::Symlink | EntryKind::Special => {
                            let old_blocks =
                                self.inodes.get(&old.ino).map_or(0, |inode| inode.blocks);
                            if self.drop_link(old.ino) {
                                self.release(old_blocks, 1);
                            }
                            let ino = self.alloc_ino();
                            self.inodes.insert(
                                ino,
                                TrackedInode {
                                    nlink: 1,
                                    blocks: new_blocks,
                                    kind: EntryKind::File,
                                },
                            );
                            self.entries.insert(
                                target.clone(),
                                TrackedEntry {
                                    kind: EntryKind::File,
                                    ino,
                                    size,
                                },
                            );
                            self.removed.remove(target);
                            self.charge_alloc(new_blocks, 1);
                        }
                        EntryKind::Directory => {
                            return Err(format!(
                                "{target} is a directory and cannot be replaced by a file"
                            ));
                        }
                    }
                } else {
                    let (parent, name) = split_parent(target)?;
                    self.add_dirent(&parent, &name)?;
                    let ino = self.alloc_ino();
                    self.inodes.insert(
                        ino,
                        TrackedInode {
                            nlink: 1,
                            blocks: new_blocks,
                            kind: EntryKind::File,
                        },
                    );
                    self.entries.insert(
                        target.clone(),
                        TrackedEntry {
                            kind: EntryKind::File,
                            ino,
                            size,
                        },
                    );
                    self.removed.remove(target);
                    self.charge_alloc(new_blocks, 1);
                }
            }
            Mutation::Symlink { target, link, .. } => {
                let link_len = link.len() as u64;
                let blocks = if link_len > 120 {
                    round_up(link_len, self.fragment)
                } else {
                    0
                };
                if let Some(old) = self.ensure_entry(target)? {
                    match old.kind {
                        EntryKind::File | EntryKind::Symlink | EntryKind::Special => {
                            let old_blocks =
                                self.inodes.get(&old.ino).map_or(0, |inode| inode.blocks);
                            if self.drop_link(old.ino) {
                                self.release(old_blocks, 1);
                            }
                            let ino = self.alloc_ino();
                            self.inodes.insert(
                                ino,
                                TrackedInode {
                                    nlink: 1,
                                    blocks,
                                    kind: EntryKind::Symlink,
                                },
                            );
                            self.entries.insert(
                                target.clone(),
                                TrackedEntry {
                                    kind: EntryKind::Symlink,
                                    ino,
                                    size: link_len,
                                },
                            );
                            self.removed.remove(target);
                            self.charge_alloc(blocks, 1);
                        }
                        EntryKind::Directory => {
                            return Err(format!(
                                "{target} is a directory and cannot be replaced by a symlink"
                            ));
                        }
                    }
                } else {
                    let (parent, name) = split_parent(target)?;
                    self.add_dirent(&parent, &name)?;
                    let ino = self.alloc_ino();
                    self.inodes.insert(
                        ino,
                        TrackedInode {
                            nlink: 1,
                            blocks,
                            kind: EntryKind::Symlink,
                        },
                    );
                    self.entries.insert(
                        target.clone(),
                        TrackedEntry {
                            kind: EntryKind::Symlink,
                            ino,
                            size: link_len,
                        },
                    );
                    self.removed.remove(target);
                    self.charge_alloc(0, 1);
                }
            }
            Mutation::Unlink { target, .. } => {
                let Some(old) = self.ensure_entry(target)? else {
                    return Err(format!("unlink {target}: target does not exist"));
                };
                if old.kind == EntryKind::Directory {
                    return Err(format!("unlink {target}: target is a directory"));
                }
                let old_blocks = self.inodes.get(&old.ino).map_or(0, |inode| inode.blocks);
                self.entries.remove(target);
                self.removed.insert(target.clone());
                let (parent, name) = split_parent(target)?;
                self.remove_dirent(&parent, &name)?;
                if self.drop_link(old.ino) {
                    self.release(old_blocks, 1);
                }
            }
            Mutation::Rmdir { target, .. } => {
                let Some(old) = self.ensure_entry(target)? else {
                    return Err(format!("rmdir {target}: target does not exist"));
                };
                if old.kind != EntryKind::Directory {
                    return Err(format!("rmdir {target}: target is not a directory"));
                }
                let old_blocks = self
                    .dirs
                    .remove(target)
                    .map(|dir| dir.allocated)
                    .or_else(|| self.inodes.get(&old.ino).map(|inode| inode.blocks))
                    .unwrap_or(0);
                self.entries.remove(target);
                self.removed.insert(target.clone());
                let (parent, name) = split_parent(target)?;
                self.remove_dirent(&parent, &name)?;
                self.inodes.remove(&old.ino);
                self.release(old_blocks, 1);
            }
        }
        Ok(())
    }
}

fn compute_space<S: GuestSource>(
    source: &mut S,
    mutations: &[Mutation],
    root_fs: &RootFsInfo,
) -> Result<SpaceEstimate> {
    let fragment = u64::from(root_fs.fragment_size.max(512));
    let mut tracker = SpaceTracker::new(source, fragment);
    for mutation in mutations {
        tracker
            .apply(mutation)
            .map_err(|reason| anyhow::anyhow!("space accounting: {reason}"))?;
    }
    let required_bytes = u64::try_from(tracker.peak_bytes.max(0)).unwrap_or(u64::MAX);
    let required_inodes = u64::try_from(tracker.peak_inodes.max(0)).unwrap_or(u64::MAX);
    Ok(SpaceEstimate {
        required_bytes,
        available_bytes: root_fs.available_bytes,
        capacity_bytes: root_fs.capacity_bytes,
        required_inodes,
        free_inodes: root_fs.free_inodes,
        sufficient: required_bytes <= root_fs.available_bytes
            && required_inodes <= root_fs.free_inodes,
    })
}

fn plan_image_inner(
    base: &OpenedImage,
    overlays: &[PathBuf],
    deletions: &[String],
) -> Result<Plan> {
    let layers = scan_layers(overlays)?;
    let mut fs = base.base_fs().map_err(anyhow::Error::msg)?;
    let mut warnings = Vec::new();
    let (target_arch, target_arch_source) = derive_target_arch(&mut fs);
    if target_arch.is_none() {
        warnings.push(
            "target ELF architecture could not be derived from the image; ELF validation skipped"
                .into(),
        );
    }
    let root_fs = base.info.root_fs.clone();
    let mut planner = Planner::new(&mut fs, &root_fs, target_arch);
    planner.warnings.append(&mut warnings);
    for layer in &layers {
        planner.apply_layer_removals(layer)?;
        planner.apply_layer_entries(layer)?;
    }
    planner.apply_interactive_deletions(deletions)?;
    let changes = planner.build_changes()?;
    let elfs = planner.final_elfs()?;
    let missing_libraries = planner.dependency_warnings(&elfs);
    let space = {
        let source = planner.tree.source_mut();
        compute_space(source, &planner.mutations, &root_fs)?
    };
    Ok(Plan {
        changes,
        mutations: planner.mutations,
        space,
        target_arch,
        target_arch_source,
        warnings: planner.warnings,
        missing_libraries,
        overlay_dirs: overlays.to_vec(),
        root_fs,
    })
}

/// Build a deterministic composition plan for ordered overlays and explicit
/// final interactive deletion intents.
pub fn plan_image_with_deletions(
    base: &OpenedImage,
    overlays: &[PathBuf],
    deletions: &[String],
) -> Result<Plan> {
    if overlays.is_empty() && deletions.is_empty() {
        bail!("at least one overlay directory or deletion intent is required");
    }
    plan_image_inner(base, overlays, deletions)
}

/// Alias for [`plan_image_with_deletions`] using explicit deletion-intent naming.
pub fn plan_image_with_intents(
    base: &OpenedImage,
    overlays: &[PathBuf],
    deletion_intents: &[String],
) -> Result<Plan> {
    plan_image_with_deletions(base, overlays, deletion_intents)
}

/// Alias for [`plan_image_with_deletions`] using delete-intent naming.
pub fn plan_image_with_delete_intents(
    base: &OpenedImage,
    overlays: &[PathBuf],
    deletion_intents: &[String],
) -> Result<Plan> {
    plan_image_with_deletions(base, overlays, deletion_intents)
}

/// Build a deterministic composition plan for one or more overlay directories.
///
/// This preserves the existing entry point and applies no interactive final
/// deletion intents.
pub fn plan_image(base: &OpenedImage, overlays: &[PathBuf]) -> Result<Plan> {
    if overlays.is_empty() {
        bail!("at least one overlay directory is required");
    }
    plan_image_inner(base, overlays, &[])
}

#[cfg(test)]
#[path = "plan_ut.rs"]
mod tests;
