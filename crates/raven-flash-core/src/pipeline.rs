// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! End-to-end composition and deployment pipeline shared by every frontend.

use anyhow::{Context, Result, bail, ensure};
use raven_image::{
    COMPOSE_STAGE_COPYING, COMPOSE_STAGE_PUBLISHING, COMPOSE_STAGE_VERIFYING,
    COMPOSE_STAGE_WRITING, ComposeChangeRecord, ComposeCounts, ComposeProvenance, ComposedImage,
    compose_image_with_provenance, human_bytes, load_for_flash, open_image, verify_image,
};
use raven_overlay::{Plan, plan_image_with_deletions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{Device, FlashStage, flash_bytes};

/// Pipeline stage shown to the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Reading and validating the selected base image.
    PreparingImage,
    /// Copying the base and applying overlay entries.
    ApplyingOverlay,
    /// Checking UFS consistency and sidecar metadata.
    VerifyingImage,
    /// Unmounting eligible partitions of the confirmed card.
    Unmounting,
    /// Revalidating the destination device under exclusive access.
    Revalidating,
    /// Writing the image to the card.
    Writing,
    /// Flushing the card.
    Flushing,
    /// Reading back and comparing every written byte.
    ReadingBack,
    /// Pipeline completed.
    Complete,
}

impl Stage {
    /// Human-readable label used by checklist and CLI output.
    pub fn label(self) -> &'static str {
        match self {
            Self::PreparingImage => "Preparing image",
            Self::ApplyingOverlay => "Applying overlay",
            Self::VerifyingImage => "Verifying image",
            Self::Unmounting => "Unmounting eligible card partitions",
            Self::Revalidating => "Revalidating destination",
            Self::Writing => "Writing",
            Self::Flushing => "Flushing",
            Self::ReadingBack => "Full read-back verification",
            Self::Complete => "Completion",
        }
    }

    /// All structural stages in display order.
    pub fn all() -> [Self; 9] {
        [
            Self::PreparingImage,
            Self::ApplyingOverlay,
            Self::VerifyingImage,
            Self::Unmounting,
            Self::Revalidating,
            Self::Writing,
            Self::Flushing,
            Self::ReadingBack,
            Self::Complete,
        ]
    }
}

/// Progress information emitted by the pipeline.
#[derive(Clone, Debug, PartialEq)]
pub struct PipelineProgress {
    /// Current stage.
    pub stage: Stage,
    /// Completed bytes or items in this stage.
    pub done: u64,
    /// Total bytes or items in this stage (zero if indeterminate).
    pub total: u64,
    /// Optional detail line.
    pub message: String,
    /// Throughput in bytes per second for transfer stages.
    pub bytes_per_second: f64,
    /// Estimated seconds remaining for transfer stages.
    pub eta_seconds: f64,
}

impl PipelineProgress {
    /// Percentage (0-100) when a total is known.
    pub fn percent(&self) -> Option<u8> {
        if self.total == 0 {
            return None;
        }
        Some(((self.done.min(self.total) * 100) / self.total) as u8)
    }
}

/// Request for one compose/save/flash pipeline run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeployRequest {
    /// Base image selected by the user.
    pub image: PathBuf,
    /// Orderered overlay directories.
    pub overlays: Vec<PathBuf>,
    /// Final interactive guest deletion intents (absolute guest paths).
    pub deletions: Vec<String>,
    /// Optional output image path for saving a customised image.
    pub output: Option<PathBuf>,
    /// Whether to write to a physical device.
    pub flash: bool,
    /// Confirmed eligible device when `flash` is true.
    pub device: Option<Device>,
}

/// Successful pipeline result.
#[derive(Clone, Debug)]
pub struct DeployResult {
    /// Final image that was verified (saved, flashed, or both).
    pub image_path: PathBuf,
    /// Composition details when overlays were applied.
    pub composed: Option<ComposedImage>,
    /// True when the image was written and read back successfully.
    pub flashed: bool,
    /// SHA-256 of the verified image bytes.
    pub image_sha256: String,
    /// Image size in bytes.
    pub image_size: u64,
    /// Number of planned overlay mutations (zero for base flashing).
    pub overlay_operations: usize,
    /// Exact number of bytes verified.
    pub verified_bytes: u64,
    /// Measured writing duration in seconds.
    pub writing_seconds: f64,
    /// Measured flushing duration in seconds.
    pub flushing_seconds: f64,
    /// Measured verification/read-back duration in seconds.
    pub verification_seconds: f64,
    /// Measured total duration in seconds.
    pub total_seconds: f64,
}

fn cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancelled(cancel) {
        bail!("cancelled");
    }
    Ok(())
}

fn map_compose_progress(stage: &'static str, done: u64, total: u64) -> PipelineProgress {
    let (stage, message) = match stage {
        COMPOSE_STAGE_COPYING => (Stage::PreparingImage, "Copying base image"),
        COMPOSE_STAGE_WRITING => (Stage::ApplyingOverlay, "Applying overlay"),
        COMPOSE_STAGE_VERIFYING => (
            Stage::VerifyingImage,
            "Checking filesystem consistency and read-back",
        ),
        COMPOSE_STAGE_PUBLISHING => (Stage::ApplyingOverlay, "Publishing image"),
        _ => (Stage::ApplyingOverlay, "Composing image"),
    };
    PipelineProgress {
        stage,
        done,
        total,
        message: message.into(),
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
    }
}

fn flash_stage(stage: FlashStage) -> Stage {
    match stage {
        FlashStage::Unmounting => Stage::Unmounting,
        FlashStage::Revalidating => Stage::Revalidating,
        FlashStage::Writing => Stage::Writing,
        FlashStage::Flushing => Stage::Flushing,
        FlashStage::ReadingBack => Stage::ReadingBack,
        FlashStage::Complete => Stage::Complete,
    }
}

fn transfer_progress(event: crate::FlashProgress) -> PipelineProgress {
    PipelineProgress {
        stage: flash_stage(event.stage),
        done: event.done,
        total: event.total,
        message: event
            .message
            .unwrap_or_else(|| flash_stage(event.stage).label().to_owned()),
        bytes_per_second: event.bytes_per_second,
        eta_seconds: event.eta_seconds,
    }
}

fn compose_provenance(plan: &Plan, source_sha256: &str) -> ComposeProvenance {
    let totals = plan.totals();
    let counts = ComposeCounts {
        added: totals.added,
        replaced: totals.replaced,
        deleted: totals.deleted,
        unchanged: totals.unchanged,
        conflicting: totals.conflicting,
        invalid: totals.invalid,
    };
    let changes = plan
        .changes
        .iter()
        .map(|change| ComposeChangeRecord {
            action: change.kind.label().to_lowercase(),
            path: change.path.clone(),
            origin: change
                .overlay_root
                .as_ref()
                .map(|path| path.display().to_string())
                .or_else(|| {
                    (change.kind == raven_overlay::ChangeKind::Deleted)
                        .then(|| "interactive deletion".into())
                }),
            reason: change.reason.clone().or_else(|| change.note.clone()),
        })
        .collect();
    ComposeProvenance {
        source_sha256: source_sha256.to_owned(),
        counts,
        changes,
    }
}

/// Execute composition, verification, optional save and optional physical flash.
///
/// The base image and its metadata are never modified. Composed images are
/// published atomically with explicit developer-modified metadata.
pub fn run_deploy(
    request: &DeployRequest,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(PipelineProgress),
) -> Result<DeployResult> {
    run_deploy_with(request, cancel, progress, |device, snapshot, report| {
        flash_bytes(device, &snapshot.bytes, Some(cancel), report)
    })
}

/// Keep image preparation in the frontend process when a separate device
/// session performs the confirmed transfer. Only verified snapshots reach it.
pub fn run_deploy_with(
    request: &DeployRequest,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(PipelineProgress),
    transfer: impl FnOnce(
        &Device,
        &raven_image::FlashImage,
        &mut dyn FnMut(crate::FlashProgress),
    ) -> Result<()>,
) -> Result<DeployResult> {
    check_cancel(cancel)?;
    ensure!(
        !request.flash || request.device.is_some(),
        "no destination device confirmed"
    );
    let has_edits = !request.overlays.is_empty() || !request.deletions.is_empty();
    if !has_edits && request.output.is_some() && !request.flash {
        bail!("select at least one overlay directory or deletion to save a customised image");
    }
    if !has_edits && !request.flash {
        bail!("nothing to do: select an overlay, deletion or destination card");
    }
    let started = std::time::Instant::now();
    let mut current_stage = Stage::PreparingImage;
    let mut stage_started = started;
    let mut writing_seconds = 0.0f64;
    let mut flushing_seconds = 0.0f64;
    let mut verification_seconds = 0.0f64;
    macro_rules! emit {
        ($sample:expr) => {{
            let sample: PipelineProgress = $sample;
            if sample.stage != current_stage {
                let elapsed = stage_started.elapsed().as_secs_f64();
                match current_stage {
                    Stage::Writing => writing_seconds += elapsed,
                    Stage::Flushing => flushing_seconds += elapsed,
                    Stage::VerifyingImage | Stage::ReadingBack => verification_seconds += elapsed,
                    _ => {}
                }
                current_stage = sample.stage;
                stage_started = std::time::Instant::now();
            }
            progress(sample);
        }};
    }
    emit!(PipelineProgress {
        stage: Stage::PreparingImage,
        done: 0,
        total: 0,
        message: format!("Validating {}", request.image.display()),
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
    });
    let base = open_image(&request.image)?;
    check_cancel(cancel)?;

    let mut temporary_dir = None;
    let mut composed = None;
    let mut image_path = request.image.clone();
    let mut image_sha256;
    let mut image_size;
    let mut overlay_operations = 0usize;

    if !has_edits {
        image_sha256 = base.info.sha256.clone();
        image_size = base.info.size;
    } else {
        emit!(PipelineProgress {
            stage: Stage::ApplyingOverlay,
            done: 0,
            total: 0,
            message: "Planning overlay changes".into(),
            bytes_per_second: 0.0,
            eta_seconds: 0.0,
        });
        let plan = plan_image_with_deletions(&base, &request.overlays, &request.deletions)
            .map_err(|error| anyhow::anyhow!("overlay planning failed: {error}"))?;
        if !plan.space.sufficient {
            bail!(
                "insufficient UFS space: required {} bytes, available {} bytes (shortage {} bytes; {} free inodes, {} required)",
                plan.space.required_bytes,
                plan.space.available_bytes,
                plan.space.shortage_bytes(),
                plan.space.free_inodes,
                plan.space.required_inodes
            );
        }
        if plan.has_blocking_issues() {
            let first = plan
                .changes
                .iter()
                .find(|change| change.kind.blocks())
                .map(|change| {
                    format!(
                        "{} ({}): {}",
                        change.path,
                        change.kind.label(),
                        change.reason.as_deref().unwrap_or("blocked")
                    )
                })
                .unwrap_or_else(|| "overlay contains blocking issues".into());
            bail!("overlay cannot be applied: {first}");
        }
        let output = match &request.output {
            Some(path) => path.clone(),
            None => {
                let dir = tempfile::tempdir().context("create temporary composition directory")?;
                let path = dir.path().join("ravenbsd-custom.img");
                temporary_dir = Some(dir);
                path
            }
        };
        overlay_operations = plan.mutations.len();
        let output_name = output
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("image");
        emit!(PipelineProgress {
            stage: Stage::ApplyingOverlay,
            done: 0,
            total: base.info.size,
            message: format!("Composing {output_name}"),
            bytes_per_second: 0.0,
            eta_seconds: 0.0,
        });
        let provenance = compose_provenance(&plan, &base.info.sha256);
        let result = compose_image_with_provenance(
            &base,
            &plan.mutations,
            Some(&provenance),
            &output,
            &mut |sample| {
                emit!(map_compose_progress(
                    sample.stage,
                    sample.done,
                    sample.total,
                ));
            },
            Some(cancel),
        )
        .map_err(|error| {
            if error.to_string().contains("cancelled") {
                anyhow::anyhow!("cancelled")
            } else {
                error
            }
        })?;
        check_cancel(cancel)?;
        emit!(PipelineProgress {
            stage: Stage::VerifyingImage,
            done: 0,
            total: 1,
            message: format!("Verifying {}", result.output.display()),
            bytes_per_second: 0.0,
            eta_seconds: 0.0,
        });
        let verified = verify_image(&result.output)
            .map_err(|error| anyhow::anyhow!("verifying composed image: {error}"))?;
        image_sha256 = verified.info.sha256;
        image_size = verified.info.size;
        image_path = result.output.clone();
        composed = Some(result);
        emit!(PipelineProgress {
            stage: Stage::VerifyingImage,
            done: 1,
            total: 1,
            message: format!("Verified customised image ({})", human_bytes(image_size)),
            bytes_per_second: 0.0,
            eta_seconds: 0.0,
        });
    }

    if request.flash {
        let device = request.device.as_ref().context("no destination device")?;
        check_cancel(cancel)?;
        emit!(PipelineProgress {
            stage: Stage::VerifyingImage,
            done: 0,
            total: 1,
            message: format!("Verifying deployable image {}", image_path.display()),
            bytes_per_second: 0.0,
            eta_seconds: 0.0,
        });
        let flash_image_data = load_for_flash(&image_path)?;
        image_sha256 = flash_image_data.info.sha256.clone();
        image_size = flash_image_data.info.size;
        ensure!(
            flash_image_data.bytes.len() as u64 == image_size,
            "verified snapshot size mismatch"
        );
        emit!(PipelineProgress {
            stage: Stage::VerifyingImage,
            done: 1,
            total: 1,
            message: format!("Image verified (SHA-256 {})", image_sha256),
            bytes_per_second: 0.0,
            eta_seconds: 0.0,
        });
        check_cancel(cancel)?;
        transfer(device, &flash_image_data, &mut |event| {
            emit!(transfer_progress(event))
        })?;
    }

    emit!(PipelineProgress {
        stage: Stage::Complete,
        done: image_size,
        total: image_size,
        message: if request.flash {
            format!(
                "All writes flushed and all {} bytes verified on {}",
                image_size,
                request
                    .device
                    .as_ref()
                    .map(|d| d.path.as_str())
                    .unwrap_or("device")
            )
        } else {
            format!("Saved verified image {}", image_path.display())
        },
        bytes_per_second: 0.0,
        eta_seconds: 0.0,
    });

    // Dropping the temporary directory removes flash-only compositions after
    // their verified bytes have been written and read back.
    drop(temporary_dir);
    let _ = (current_stage, stage_started);
    let total_seconds = started.elapsed().as_secs_f64();
    Ok(DeployResult {
        image_path,
        composed,
        flashed: request.flash,
        image_sha256,
        image_size,
        overlay_operations,
        verified_bytes: image_size,
        writing_seconds,
        flushing_seconds,
        verification_seconds,
        total_seconds,
    })
}
