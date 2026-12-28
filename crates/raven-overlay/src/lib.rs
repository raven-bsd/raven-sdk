// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Overlay discovery, filesystem diff planning, ELF validation and space checks.
//!
//! An overlay is an ordinary host directory whose relative paths map to
//! absolute paths in the target UFS root filesystem. Overlay symlinks are
//! preserved as symlinks and never followed on the host.

#![deny(unsafe_code)]

pub mod elf;
mod manifest;
mod plan;

pub use elf::{ElfAnalysis, ElfArch, analyze_elf, is_elf, parse_arch};
pub use manifest::{
    OVERLAY_MANIFEST_FILENAME, OVERLAY_MANIFEST_VERSION, OverlayManifest, RemoveSpec,
    load_overlay_manifest, parse_overlay_manifest,
};
pub use plan::{Change, ChangeKind, EntryKind, Plan, SpaceEstimate, detect_image_arch, plan_image};

/// Short name for a UFS file type.
pub fn kind_name(kind: ufs_core::FileType) -> &'static str {
    raven_image::kind_name(kind)
}
