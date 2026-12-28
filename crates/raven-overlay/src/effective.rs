// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Read-only effective guest filesystem tree over a base image plus ordered
//! overlay edits and reversible staged deletions.
//!
//! Path lookup never follows an intermediate symbolic link. Base directories
//! are read lazily only when listed or traversed. Traversals are bounded in
//! depth and entry count and accept an optional cancellation flag.

use crate::elf::ElfAnalysis;
use crate::plan::EntryKind;
use raven_image::{BaseEntry, BaseFs, Timespec, normalize_target};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

/// Default maximum directory nesting accepted while walking the effective tree.
pub const MAX_TREE_DEPTH: usize = 128;
/// Default maximum number of entries collected by a full tree traversal.
pub const MAX_TREE_ENTRIES: usize = 200_000;

/// Bounds applied to effective tree traversals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeLimits {
    /// Maximum directory depth below the root.
    pub max_depth: usize,
    /// Maximum number of entries visited by one traversal.
    pub max_entries: usize,
}

impl Default for TreeLimits {
    fn default() -> Self {
        Self {
            max_depth: MAX_TREE_DEPTH,
            max_entries: MAX_TREE_ENTRIES,
        }
    }
}

/// Bounded error returned by effective tree operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeError {
    /// The requested path is relative, contains traversal, or is unsupported.
    InvalidPath(String),
    /// A cancellation flag was observed during traversal.
    Cancelled,
    /// Directory nesting exceeded the configured maximum.
    DepthExceeded {
        /// Path at which the limit was reached.
        path: String,
        /// Maximum depth configured.
        depth: usize,
    },
    /// The number of visited entries exceeded the configured maximum.
    EntryLimitExceeded {
        /// Maximum entries configured.
        limit: usize,
    },
    /// A directory inode repeated in its own ancestry.
    Cycle {
        /// Path that closed the cycle.
        path: String,
    },
    /// An intermediate path component is not a directory.
    NotDirectory {
        /// Offending path component.
        path: String,
        /// Actual entry kind.
        kind: EntryKind,
    },
    /// The parent directory for a new entry does not exist.
    MissingParent {
        /// Entry being inserted.
        path: String,
        /// Missing parent directory.
        parent: String,
    },
    /// A base source lookup failed.
    Source(String),
    /// An operation is not supported by the effective tree.
    Unsupported(String),
}

impl fmt::Display for TreeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(reason) => write!(formatter, "invalid effective path: {reason}"),
            Self::Cancelled => formatter.write_str("effective tree traversal cancelled"),
            Self::DepthExceeded { path, depth } => {
                write!(
                    formatter,
                    "{path}: maximum directory depth {depth} exceeded"
                )
            }
            Self::EntryLimitExceeded { limit } => {
                write!(
                    formatter,
                    "effective tree traversal exceeded {limit} entries"
                )
            }
            Self::Cycle { path } => write!(formatter, "directory cycle detected at {path}"),
            Self::NotDirectory { path, kind } => {
                write!(
                    formatter,
                    "{path} is a {}, expected a directory",
                    kind.label()
                )
            }
            Self::MissingParent { path, parent } => {
                write!(
                    formatter,
                    "{path}: parent directory {parent} does not exist"
                )
            }
            Self::Source(reason) => write!(formatter, "base filesystem error: {reason}"),
            Self::Unsupported(reason) => write!(formatter, "{reason}"),
        }
    }
}

impl std::error::Error for TreeError {}

/// Metadata attached to an effective entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EntryMetadata {
    /// Permission and set-id bits.
    pub mode: u16,
    /// Owner user id.
    pub uid: u32,
    /// Owner group id.
    pub gid: u32,
    /// Modification time.
    pub mtime: Timespec,
    /// Content size in bytes (link target length for symlinks).
    pub size: u64,
    /// Base filesystem inode number when available.
    pub ino: Option<u64>,
    /// Hard-link count for base entries.
    pub nlink: u32,
    /// Allocated 512-byte blocks held by the entry.
    pub blocks: u64,
}

impl EntryMetadata {
    /// Return the owned attributes used in change previews.
    pub fn attributes(&self, kind: EntryKind) -> crate::plan::EntryAttributes {
        crate::plan::EntryAttributes {
            kind,
            mode: self.mode,
            uid: self.uid,
            gid: self.gid,
            size: self.size,
            mtime: self.mtime,
        }
    }
}

/// A directory entry returned by a backing source (normally [`BaseFs`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceEntry {
    /// Object kind.
    pub kind: EntryKind,
    /// Object metadata.
    pub metadata: EntryMetadata,
}

/// Read-only backing source for the effective tree.
///
/// Implementations must not follow an intermediate symbolic link.
pub trait GuestSource {
    /// Look up one path without following its final component.
    fn lstat(&mut self, path: &str) -> Result<Option<SourceEntry>, String>;
    /// List direct child names of an existing directory.
    fn read_dir(&mut self, path: &str) -> Result<Vec<String>, String>;
    /// Read the target of a symbolic link.
    fn read_link(&mut self, path: &str) -> Result<String, String>;
    /// Hash a regular file when the source can provide content hashes.
    fn hash_regular(&mut self, _path: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
}

impl GuestSource for BaseFs {
    fn lstat(&mut self, path: &str) -> Result<Option<SourceEntry>, String> {
        match BaseFs::lstat(self, path)? {
            BaseEntry::Missing => Ok(None),
            BaseEntry::Present(attr) => {
                let kind = match attr.kind {
                    ufs_core::FileType::Regular => EntryKind::File,
                    ufs_core::FileType::Directory => EntryKind::Directory,
                    ufs_core::FileType::Symlink => EntryKind::Symlink,
                    _ => EntryKind::Special,
                };
                Ok(Some(SourceEntry {
                    kind,
                    metadata: EntryMetadata {
                        mode: attr.mode,
                        uid: attr.uid,
                        gid: attr.gid,
                        mtime: attr.mtime,
                        size: attr.size,
                        ino: Some(u64::from(attr.ino)),
                        nlink: attr.nlink,
                        blocks: attr.blocks,
                    },
                }))
            }
        }
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<String>, String> {
        BaseFs::read_dir(self, path)
    }

    fn read_link(&mut self, path: &str) -> Result<String, String> {
        match BaseFs::lstat(self, path)? {
            BaseEntry::Present(attr) => BaseFs::read_link(self, &attr),
            BaseEntry::Missing => Err(format!("{path} does not exist")),
        }
    }

    fn hash_regular(&mut self, path: &str) -> Result<Option<String>, String> {
        match BaseFs::lstat(self, path)? {
            BaseEntry::Present(attr) if attr.kind == ufs_core::FileType::Regular => {
                BaseFs::hash_regular(self, &attr).map(Some)
            }
            BaseEntry::Present(_) | BaseEntry::Missing => Ok(None),
        }
    }
}

impl<S: GuestSource + ?Sized> GuestSource for &mut S {
    fn lstat(&mut self, path: &str) -> Result<Option<SourceEntry>, String> {
        (**self).lstat(path)
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<String>, String> {
        (**self).read_dir(path)
    }

    fn read_link(&mut self, path: &str) -> Result<String, String> {
        (**self).read_link(path)
    }

    fn hash_regular(&mut self, path: &str) -> Result<Option<String>, String> {
        (**self).hash_regular(path)
    }
}

/// Origin of an effective entry or staged deletion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryOrigin {
    /// Entry from the source image.
    Base,
    /// Entry or removal declared by an ordered overlay layer.
    Overlay {
        /// One-based overlay index in display order.
        index: usize,
        /// Overlay root directory.
        root: PathBuf,
    },
    /// Pending interactive edit.
    Interactive,
}

impl EntryOrigin {
    /// One-based overlay index when this origin belongs to an overlay.
    pub fn overlay_index(&self) -> Option<usize> {
        match self {
            Self::Overlay { index, .. } => Some(*index),
            Self::Base | Self::Interactive => None,
        }
    }

    /// Overlay root directory when this origin belongs to an overlay.
    pub fn overlay_root(&self) -> Option<PathBuf> {
        match self {
            Self::Overlay { root, .. } => Some(root.clone()),
            Self::Base | Self::Interactive => None,
        }
    }

    /// Whether this origin came from an overlay layer.
    pub fn is_overlay(&self) -> bool {
        matches!(self, Self::Overlay { .. })
    }
}

/// Pending state of an entry relative to the source image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingState {
    /// Unchanged source entry.
    Unchanged,
    /// New entry absent from the source image.
    Added,
    /// Existing source entry replaced or metadata changed.
    Replaced,
    /// Pending removal (tombstone).
    Deleted,
}

/// One effective entry with provenance, metadata and draft history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveEntry {
    /// Absolute guest path.
    pub path: String,
    /// Entry kind.
    pub kind: EntryKind,
    /// Supplying origin.
    pub origin: EntryOrigin,
    /// Entry metadata.
    pub metadata: EntryMetadata,
    /// Pending state relative to the base image.
    pub pending: PendingState,
    /// Previous draft retained for replacements and Undo.
    pub prior: Option<Box<EffectiveEntry>>,
    /// Host file path for overlay regular files.
    pub host: Option<PathBuf>,
    /// Link target for symbolic links.
    pub link: Option<String>,
    /// SHA-256 of a regular file when known.
    pub sha256: Option<String>,
    /// ELF analysis for overlay regular files.
    pub elf: Option<ElfAnalysis>,
    /// Optional explanation for invalid or conflicting drafts.
    pub reason: Option<String>,
}

impl EffectiveEntry {
    /// Construct a source-image entry.
    pub fn from_source(
        path: String,
        kind: EntryKind,
        metadata: EntryMetadata,
        link: Option<String>,
    ) -> Self {
        Self {
            path,
            kind,
            origin: EntryOrigin::Base,
            metadata,
            pending: PendingState::Unchanged,
            prior: None,
            host: None,
            link,
            sha256: None,
            elf: None,
            reason: None,
        }
    }
}

/// Staged deletion retained for display and Undo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tombstone {
    /// Absolute guest path.
    pub path: String,
    /// Kind of the removed entry.
    pub kind: EntryKind,
    /// Original owner of the removed entry.
    pub origin: EntryOrigin,
    /// Attributes of the entry before removal.
    pub metadata: EntryMetadata,
    /// The complete entry draft removed (including its own prior chain).
    pub prior: Option<Box<EffectiveEntry>>,
    /// Origin of the operation that staged the removal.
    pub removed_by: EntryOrigin,
    /// Human-readable reason for the staged removal.
    pub reason: Option<String>,
    /// True when deleting a pending overlay addition cancelled it instead of
    /// creating a guest deletion.
    pub cancelled_addition: bool,
}

/// Node returned when tombstone visibility is requested.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffectiveNode {
    /// Current effective entry.
    Present(EffectiveEntry),
    /// Staged deletion.
    Deleted(Tombstone),
}

impl EffectiveNode {
    /// Absolute guest path.
    pub fn path(&self) -> &str {
        match self {
            Self::Present(entry) => &entry.path,
            Self::Deleted(tombstone) => &tombstone.path,
        }
    }

    /// Pending state represented by this node.
    pub fn pending_state(&self) -> PendingState {
        match self {
            Self::Present(entry) => entry.pending,
            Self::Deleted(_) => PendingState::Deleted,
        }
    }
}

/// Kind constraint for a removal request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemovalKind {
    /// Remove any existing file, link or directory.
    Any,
    /// Require a non-directory file or symbolic link.
    File,
    /// Require a directory and remove its subtree bottom-up.
    Directory,
}

/// One entry removed by a tree removal operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedEntry {
    /// Absolute guest path.
    pub path: String,
    /// Kind before removal.
    pub kind: EntryKind,
    /// Origin of the removed entry.
    pub origin: EntryOrigin,
    /// Metadata before removal.
    pub metadata: EntryMetadata,
    /// True when a pending addition was cancelled rather than deleted.
    pub cancelled_addition: bool,
    /// Origin of the removal operation.
    pub removed_by: EntryOrigin,
    /// Human-readable reason.
    pub reason: Option<String>,
}

/// Result of staging one removal request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoveOutcome {
    /// Normalized requested path.
    pub path: String,
    /// Requested kind constraint.
    pub kind: RemovalKind,
    /// Removed entries in stable child-before-parent order.
    pub entries: Vec<RemovedEntry>,
    /// True when the target was already absent or already staged as deleted.
    pub no_op: bool,
    /// Type mismatch or unsupported-target conflict; no entry was changed.
    pub conflict: Option<String>,
}

struct UndoFrame {
    previous: Vec<(String, Option<EffectiveNode>)>,
}

/// Effective guest tree over a read-only source plus ordered changes.
pub struct EffectiveTree<S: GuestSource> {
    source: S,
    limits: TreeLimits,
    nodes: BTreeMap<String, EffectiveNode>,
    undo_stack: Vec<UndoFrame>,
}

fn parent_path(path: &str) -> Option<String> {
    if path == "/" {
        return None;
    }
    match path.rfind('/') {
        Some(0) => Some("/".into()),
        Some(index) => Some(path[..index].to_owned()),
        None => None,
    }
}

fn basename(path: &str) -> Option<&str> {
    if path == "/" {
        return None;
    }
    path.rsplit('/').next()
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<(), TreeError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        Err(TreeError::Cancelled)
    } else {
        Ok(())
    }
}

impl<S: GuestSource> EffectiveTree<S> {
    /// Create an effective tree over a backing source.
    pub fn new(source: S) -> Self {
        Self::with_limits(source, TreeLimits::default())
    }

    /// Create an effective tree with explicit traversal bounds.
    pub fn with_limits(source: S, limits: TreeLimits) -> Self {
        Self {
            source,
            limits,
            nodes: BTreeMap::new(),
            undo_stack: Vec::new(),
        }
    }

    /// Borrow the backing source.
    pub fn source(&self) -> &S {
        &self.source
    }

    /// Mutably borrow the backing source.
    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    /// Look up one path without following any intermediate symbolic link.
    pub fn lookup_node(&mut self, path: &str) -> Result<Option<EffectiveNode>, TreeError> {
        let normalized = normalize_target(path).map_err(TreeError::InvalidPath)?;
        if normalized == "/" {
            if let Some(node) = self.nodes.get("/") {
                return Ok(Some(node.clone()));
            }
            return match self.source.lstat("/").map_err(TreeError::Source)? {
                Some(source_entry) => {
                    let link = if source_entry.kind == EntryKind::Symlink {
                        Some(self.source.read_link("/").map_err(TreeError::Source)?)
                    } else {
                        None
                    };
                    Ok(Some(EffectiveNode::Present(EffectiveEntry::from_source(
                        "/".into(),
                        source_entry.kind,
                        source_entry.metadata,
                        link,
                    ))))
                }
                None => Ok(None),
            };
        }
        let parts: Vec<&str> = normalized
            .trim_start_matches('/')
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        let mut current = String::new();
        let mut overlaid_ancestor = false;
        for (index, part) in parts.iter().enumerate() {
            current.push('/');
            current.push_str(part);
            let final_component = index + 1 == parts.len();
            if let Some(node) = self.nodes.get(&current).cloned() {
                match node {
                    EffectiveNode::Present(entry) => {
                        if !final_component && entry.kind != EntryKind::Directory {
                            return Err(TreeError::NotDirectory {
                                path: current,
                                kind: entry.kind,
                            });
                        }
                        if final_component {
                            return Ok(Some(EffectiveNode::Present(entry)));
                        }
                        if entry.origin != EntryOrigin::Base
                            && entry.pending != PendingState::Unchanged
                        {
                            overlaid_ancestor = true;
                        }
                    }
                    EffectiveNode::Deleted(tombstone) => {
                        if final_component {
                            return Ok(Some(EffectiveNode::Deleted(tombstone)));
                        }
                        return Ok(None);
                    }
                }
                continue;
            }
            match self.source.lstat(&current) {
                Err(reason) => {
                    if overlaid_ancestor {
                        return Ok(None);
                    }
                    return Err(TreeError::Source(reason));
                }
                Ok(None) => return Ok(None),
                Ok(Some(source_entry)) => {
                    if !final_component && source_entry.kind != EntryKind::Directory {
                        return Err(TreeError::NotDirectory {
                            path: current,
                            kind: source_entry.kind,
                        });
                    }
                    if final_component {
                        let link = if source_entry.kind == EntryKind::Symlink {
                            Some(self.source.read_link(&current).map_err(TreeError::Source)?)
                        } else {
                            None
                        };
                        return Ok(Some(EffectiveNode::Present(EffectiveEntry::from_source(
                            current,
                            source_entry.kind,
                            source_entry.metadata,
                            link,
                        ))));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Look up one present effective entry.
    pub fn lookup(&mut self, path: &str) -> Result<Option<EffectiveEntry>, TreeError> {
        match self.lookup_node(path)? {
            Some(EffectiveNode::Present(entry)) => Ok(Some(entry)),
            Some(EffectiveNode::Deleted(_)) | None => Ok(None),
        }
    }

    /// Look up a staged tombstone by path.
    pub fn tombstone(&self, path: &str) -> Option<Tombstone> {
        let normalized = normalize_target(path).ok()?;
        match self.nodes.get(&normalized) {
            Some(EffectiveNode::Deleted(tombstone)) => Some(tombstone.clone()),
            _ => None,
        }
    }

    /// All staged tombstones sorted by path.
    pub fn tombstones(&self) -> Vec<Tombstone> {
        self.nodes
            .values()
            .filter_map(|node| match node {
                EffectiveNode::Deleted(tombstone) => Some(tombstone.clone()),
                EffectiveNode::Present(_) => None,
            })
            .collect()
    }

    /// Insert or replace an effective entry draft.
    pub fn put_entry(&mut self, mut entry: EffectiveEntry) -> Result<(), TreeError> {
        let normalized = normalize_target(&entry.path).map_err(TreeError::InvalidPath)?;
        if normalized != "/" {
            let parent = parent_path(&normalized).unwrap_or_else(|| "/".into());
            match self.lookup_node(&parent)? {
                Some(EffectiveNode::Present(parent_entry))
                    if parent_entry.kind == EntryKind::Directory => {}
                Some(EffectiveNode::Present(parent_entry)) => {
                    return Err(TreeError::NotDirectory {
                        path: parent,
                        kind: parent_entry.kind,
                    });
                }
                Some(EffectiveNode::Deleted(_)) | None => {
                    return Err(TreeError::MissingParent {
                        path: normalized,
                        parent,
                    });
                }
            }
        }
        entry.path = normalized.clone();
        self.nodes.insert(normalized, EffectiveNode::Present(entry));
        Ok(())
    }

    /// Read the target of an effective symbolic link without following it.
    pub fn read_link(&mut self, path: &str) -> Result<String, TreeError> {
        let normalized = normalize_target(path).map_err(TreeError::InvalidPath)?;
        match self.lookup_node(&normalized)? {
            Some(EffectiveNode::Present(entry)) if entry.kind == EntryKind::Symlink => {
                if let Some(link) = entry.link {
                    Ok(link)
                } else {
                    self.source
                        .read_link(&normalized)
                        .map_err(TreeError::Source)
                }
            }
            Some(EffectiveNode::Present(entry)) => Err(TreeError::Unsupported(format!(
                "{normalized} is a {}, not a symbolic link",
                entry.kind.label()
            ))),
            Some(EffectiveNode::Deleted(_)) | None => Err(TreeError::Unsupported(format!(
                "{normalized} does not exist"
            ))),
        }
    }

    fn collect_children(
        &mut self,
        dir: &str,
        include_deleted: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<EffectiveNode>, TreeError> {
        check_cancel(cancel)?;
        let normalized = normalize_target(dir).map_err(TreeError::InvalidPath)?;
        let dir_entry = match self.lookup_node(&normalized)? {
            Some(EffectiveNode::Present(entry)) if entry.kind == EntryKind::Directory => entry,
            Some(EffectiveNode::Present(entry)) => {
                return Err(TreeError::NotDirectory {
                    path: normalized,
                    kind: entry.kind,
                });
            }
            Some(EffectiveNode::Deleted(_)) => {
                if !include_deleted {
                    return Ok(Vec::new());
                }
                let prefix = if normalized == "/" {
                    "/".to_owned()
                } else {
                    format!("{normalized}/")
                };
                let mut tombstones = Vec::new();
                for (path, node) in &self.nodes {
                    if !path.starts_with(&prefix) {
                        continue;
                    }
                    if parent_path(path).as_deref() == Some(normalized.as_str())
                        && let EffectiveNode::Deleted(child) = node
                    {
                        tombstones.push(EffectiveNode::Deleted(child.clone()));
                    }
                }
                tombstones.sort_by(|left, right| left.path().cmp(right.path()));
                return Ok(tombstones);
            }
            None => {
                return Err(TreeError::Unsupported(format!(
                    "directory {normalized} does not exist"
                )));
            }
        };
        let mut names: BTreeSet<String> = BTreeSet::new();
        match self.source.lstat(&normalized) {
            Ok(Some(source_entry)) if source_entry.kind == EntryKind::Directory => {
                let listed = self.source.read_dir(&normalized).map_err(|reason| {
                    TreeError::Source(format!("read directory {normalized}: {reason}"))
                })?;
                for name in listed {
                    if !name.is_empty() && name != "." && name != ".." {
                        names.insert(name);
                    }
                }
            }
            Ok(_) => {}
            Err(reason) => {
                let overlaid = dir_entry.origin != EntryOrigin::Base
                    && dir_entry.pending != PendingState::Unchanged;
                if !overlaid {
                    return Err(TreeError::Source(reason));
                }
            }
        }
        let prefix = if normalized == "/" {
            "/".to_owned()
        } else {
            format!("{normalized}/")
        };
        {
            for path in self.nodes.range(prefix.clone()..).map(|(path, _)| path) {
                if !path.starts_with(&prefix) {
                    break;
                }
                if parent_path(path).as_deref() == Some(normalized.as_str())
                    && let Some(name) = basename(path)
                {
                    names.insert(name.to_owned());
                }
            }
        }
        let mut result = Vec::new();
        for name in names {
            check_cancel(cancel)?;
            let child = if normalized == "/" {
                format!("/{name}")
            } else {
                format!("{normalized}/{name}")
            };
            if let Some(node) = self.lookup_node(&child)? {
                match node {
                    EffectiveNode::Present(entry) => result.push(EffectiveNode::Present(entry)),
                    EffectiveNode::Deleted(tombstone) => {
                        if include_deleted {
                            result.push(EffectiveNode::Deleted(tombstone));
                        }
                    }
                }
            }
        }
        Ok(result)
    }

    /// List present direct children deterministically by name.
    pub fn children(
        &mut self,
        dir: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<EffectiveEntry>, TreeError> {
        let mut entries = Vec::new();
        for node in self.collect_children(dir, false, cancel)? {
            if let EffectiveNode::Present(entry) = node {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    /// List direct children including staged tombstones.
    pub fn children_with_tombstones(
        &mut self,
        dir: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<EffectiveNode>, TreeError> {
        self.collect_children(dir, true, cancel)
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_tree(
        &mut self,
        path: &str,
        entry: EffectiveEntry,
        include_deleted: bool,
        cancel: Option<&AtomicBool>,
        result: &mut BTreeMap<String, EffectiveNode>,
        count: &mut usize,
        ancestors: &mut Vec<u64>,
        depth: usize,
    ) -> Result<(), TreeError> {
        check_cancel(cancel)?;
        if depth > self.limits.max_depth {
            return Err(TreeError::DepthExceeded {
                path: path.to_owned(),
                depth: self.limits.max_depth,
            });
        }
        *count += 1;
        if *count > self.limits.max_entries {
            return Err(TreeError::EntryLimitExceeded {
                limit: self.limits.max_entries,
            });
        }
        result.insert(path.to_owned(), EffectiveNode::Present(entry.clone()));
        if entry.kind != EntryKind::Directory {
            return Ok(());
        }
        if let Some(ino) = entry.metadata.ino {
            if ancestors.contains(&ino) {
                return Err(TreeError::Cycle {
                    path: path.to_owned(),
                });
            }
            ancestors.push(ino);
        }
        let children = self.collect_children(path, include_deleted, cancel)?;
        for child in children {
            match child {
                EffectiveNode::Present(child_entry) => {
                    let child_path = child_entry.path.clone();
                    self.visit_tree(
                        &child_path,
                        child_entry,
                        include_deleted,
                        cancel,
                        result,
                        count,
                        ancestors,
                        depth + 1,
                    )?;
                }
                EffectiveNode::Deleted(_) => {}
            }
        }
        if entry.kind == EntryKind::Directory && entry.metadata.ino.is_some() {
            ancestors.pop();
        }
        Ok(())
    }

    fn collect_tree(
        &mut self,
        include_deleted: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<BTreeMap<String, EffectiveNode>, TreeError> {
        check_cancel(cancel)?;
        let mut result = BTreeMap::new();
        let mut count = 0usize;
        let mut ancestors = Vec::new();
        if let Some(EffectiveNode::Present(root)) = self.lookup_node("/")? {
            self.visit_tree(
                "/",
                root,
                include_deleted,
                cancel,
                &mut result,
                &mut count,
                &mut ancestors,
                0,
            )?;
        }
        if include_deleted {
            let tombstones: Vec<Tombstone> = self.tombstones();
            for tombstone in tombstones {
                if let std::collections::btree_map::Entry::Vacant(slot) =
                    result.entry(tombstone.path.clone())
                {
                    count += 1;
                    if count > self.limits.max_entries {
                        return Err(TreeError::EntryLimitExceeded {
                            limit: self.limits.max_entries,
                        });
                    }
                    slot.insert(EffectiveNode::Deleted(tombstone));
                }
            }
        }
        Ok(result)
    }

    /// List every present effective entry in stable path order.
    pub fn list(&mut self, cancel: Option<&AtomicBool>) -> Result<Vec<EffectiveEntry>, TreeError> {
        let nodes = self.collect_tree(false, cancel)?;
        Ok(nodes
            .into_values()
            .filter_map(|node| match node {
                EffectiveNode::Present(entry) => Some(entry),
                EffectiveNode::Deleted(_) => None,
            })
            .collect())
    }

    /// List present entries and staged tombstones in stable path order.
    pub fn list_with_tombstones(
        &mut self,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<EffectiveNode>, TreeError> {
        let nodes = self.collect_tree(true, cancel)?;
        Ok(nodes.into_values().collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_subtree(
        &mut self,
        entry: EffectiveEntry,
        cancel: Option<&AtomicBool>,
        result: &mut Vec<EffectiveEntry>,
        count: &mut usize,
        ancestors: &mut Vec<u64>,
        depth: usize,
    ) -> Result<(), TreeError> {
        check_cancel(cancel)?;
        if depth > self.limits.max_depth {
            return Err(TreeError::DepthExceeded {
                path: entry.path.clone(),
                depth: self.limits.max_depth,
            });
        }
        *count += 1;
        if *count > self.limits.max_entries {
            return Err(TreeError::EntryLimitExceeded {
                limit: self.limits.max_entries,
            });
        }
        if entry.kind == EntryKind::Directory {
            if let Some(ino) = entry.metadata.ino {
                if ancestors.contains(&ino) {
                    return Err(TreeError::Cycle {
                        path: entry.path.clone(),
                    });
                }
                ancestors.push(ino);
            }
            let path = entry.path.clone();
            let children = self.collect_children(&path, false, cancel)?;
            for child in children {
                if let EffectiveNode::Present(child_entry) = child {
                    self.visit_subtree(child_entry, cancel, result, count, ancestors, depth + 1)?;
                }
            }
            if entry.metadata.ino.is_some() {
                ancestors.pop();
            }
        }
        result.push(entry);
        Ok(())
    }

    /// Enumerate a present subtree in stable child-before-parent order.
    pub fn subtree(
        &mut self,
        root: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<EffectiveEntry>, TreeError> {
        let normalized = normalize_target(root).map_err(TreeError::InvalidPath)?;
        let entry = match self.lookup_node(&normalized)? {
            Some(EffectiveNode::Present(entry)) => entry,
            Some(EffectiveNode::Deleted(_)) | None => return Ok(Vec::new()),
        };
        let mut result = Vec::new();
        let mut count = 0usize;
        let mut ancestors = Vec::new();
        self.visit_subtree(entry, cancel, &mut result, &mut count, &mut ancestors, 0)?;
        Ok(result)
    }

    /// Stage removal of a path (or directory subtree).
    ///
    /// Pending overlay additions are cancelled instead of producing guest
    /// deletions. Base entries and replacements remain as tombstones with
    /// `cancelled_addition == false`. All changes are grouped into one Undo
    /// frame.
    pub fn remove_path(
        &mut self,
        path: &str,
        kind: RemovalKind,
        removed_by: EntryOrigin,
        reason: Option<String>,
        cancel: Option<&AtomicBool>,
    ) -> Result<RemoveOutcome, TreeError> {
        check_cancel(cancel)?;
        let normalized = normalize_target(path).map_err(TreeError::InvalidPath)?;
        if normalized == "/" {
            return Err(TreeError::InvalidPath(
                "the filesystem root cannot be removed".into(),
            ));
        }
        let entry = match self.lookup_node(&normalized)? {
            Some(EffectiveNode::Present(entry)) => entry,
            Some(EffectiveNode::Deleted(_)) | None => {
                return Ok(RemoveOutcome {
                    path: normalized,
                    kind,
                    entries: Vec::new(),
                    no_op: true,
                    conflict: None,
                });
            }
        };
        let type_conflict = match kind {
            RemovalKind::File => {
                if entry.kind == EntryKind::Directory {
                    Some(format!(
                        "type mismatch: {normalized} is a directory, not a file"
                    ))
                } else if entry.kind == EntryKind::Special {
                    Some(format!(
                        "unsupported special file cannot be removed: {normalized}"
                    ))
                } else {
                    None
                }
            }
            RemovalKind::Directory => {
                if entry.kind != EntryKind::Directory {
                    Some(format!(
                        "type mismatch: {normalized} is a {}, not a directory",
                        entry.kind.label()
                    ))
                } else {
                    None
                }
            }
            RemovalKind::Any => {
                if entry.kind == EntryKind::Special {
                    Some(format!(
                        "unsupported special file cannot be removed: {normalized}"
                    ))
                } else {
                    None
                }
            }
        };
        if let Some(conflict) = type_conflict {
            return Ok(RemoveOutcome {
                path: normalized,
                kind,
                entries: Vec::new(),
                no_op: false,
                conflict: Some(conflict),
            });
        }
        let targets = if entry.kind == EntryKind::Directory {
            self.subtree(&normalized, cancel)?
        } else {
            vec![entry]
        };
        if targets.is_empty() {
            return Ok(RemoveOutcome {
                path: normalized,
                kind,
                entries: Vec::new(),
                no_op: true,
                conflict: None,
            });
        }
        let mut previous = Vec::with_capacity(targets.len());
        let mut removed = Vec::with_capacity(targets.len());
        for entry in targets {
            check_cancel(cancel)?;
            let cancelled_addition = entry.pending == PendingState::Added;
            let tombstone = Tombstone {
                path: entry.path.clone(),
                kind: entry.kind,
                origin: entry.origin.clone(),
                metadata: entry.metadata.clone(),
                prior: Some(Box::new(entry.clone())),
                removed_by: removed_by.clone(),
                reason: reason.clone(),
                cancelled_addition,
            };
            previous.push((entry.path.clone(), self.nodes.get(&entry.path).cloned()));
            self.nodes
                .insert(entry.path.clone(), EffectiveNode::Deleted(tombstone));
            removed.push(RemovedEntry {
                path: entry.path.clone(),
                kind: entry.kind,
                origin: entry.origin.clone(),
                metadata: entry.metadata,
                cancelled_addition,
                removed_by: removed_by.clone(),
                reason: reason.clone(),
            });
        }
        self.undo_stack.push(UndoFrame { previous });
        Ok(RemoveOutcome {
            path: normalized,
            kind,
            entries: removed,
            no_op: false,
            conflict: None,
        })
    }

    /// Whether a staged removal group can be undone.
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    /// Undo the most recent removal group. Returns true when something was restored.
    pub fn undo(&mut self) -> bool {
        let Some(frame) = self.undo_stack.pop() else {
            return false;
        };
        for (path, previous) in frame.previous {
            match previous {
                Some(node) => {
                    self.nodes.insert(path, node);
                }
                None => {
                    self.nodes.remove(&path);
                }
            }
        }
        true
    }

    /// Undo all staged removal groups, returning the number of groups undone.
    pub fn undo_all(&mut self) -> usize {
        let mut groups = 0usize;
        while self.undo() {
            groups += 1;
        }
        groups
    }
}

#[cfg(test)]
#[path = "effective_ut.rs"]
mod tests;
