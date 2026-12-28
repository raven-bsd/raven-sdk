// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! Command-line parsing, non-interactive commands and exit codes.

use raven_flash_core::human_bytes;
use raven_image::{
    ComposeChangeRecord, ComposeCounts, ComposeProvenance, ComposedImage, ImageInfo, OpenedImage,
    SidecarState, compose_image_with_provenance, open_image, verify_image,
};
use raven_overlay::{ChangeKind, EntryKind, Plan, plan_image_with_deletions};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

pub const EXIT_OK: u8 = 0;
pub const EXIT_ERROR: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_VERIFY: u8 = 3;
pub const EXIT_OVERLAY: u8 = 4;
pub const EXIT_SPACE: u8 = 5;
pub const EXIT_DEVICE: u8 = 6;

/// Parsed command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Launch the interactive TUI with optional initial selections.
    Tui {
        image: Option<PathBuf>,
        overlays: Vec<PathBuf>,
        ascii: bool,
    },
    /// List eligible deployment devices.
    List { verbose: bool },
    /// Verify an image (structure, checksum, UFS consistency).
    Verify { image: PathBuf, verbose: bool },
    /// Display image information.
    Inspect { image: PathBuf, verbose: bool },
    /// Preview overlay changes without modifying anything.
    Preview {
        image: PathBuf,
        overlays: Vec<PathBuf>,
        deletions: Vec<String>,
        verbose: bool,
    },
    /// Compose a customised image without flashing.
    Compose {
        image: PathBuf,
        overlays: Vec<PathBuf>,
        deletions: Vec<String>,
        output: PathBuf,
        verbose: bool,
    },
    /// Print help.
    Help,
    /// Print version.
    Version,
}

/// CLI failure with a process exit code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliError {
    /// Exit code.
    pub code: u8,
    /// Concise error message.
    pub message: String,
}

impl CliError {
    pub fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

const USAGE: &str = "\
usage:
  raven-flash                              launch interactive TUI
  raven-flash IMAGE [--overlay DIR ...]    launch TUI with selections
  raven-flash list [--verbose]             list eligible deployment devices
  raven-flash verify IMAGE [--verbose]     verify an image
  raven-flash inspect IMAGE [--verbose]    display image information
  raven-flash preview IMAGE [--overlay DIR ...] [--delete GUEST_PATH ...]
  raven-flash compose IMAGE [--overlay DIR ...] [--delete GUEST_PATH ...] --output OUTPUT

Inspection, preview and composition are non-interactive. Physical flashing is available only through the interactive TUI. Select one eligible card, then press the displayed Flash action once; the privileged helper independently observes that activation on the terminal and no typed device path or second confirmation prompt is used.
";

fn take_overlay_value(
    args: &[String],
    index: &mut usize,
    overlays: &mut Vec<PathBuf>,
) -> Result<(), CliError> {
    let value = args
        .get(*index + 1)
        .ok_or_else(|| CliError::new(EXIT_USAGE, "--overlay requires a directory"))?;
    overlays.push(PathBuf::from(value));
    *index += 2;
    Ok(())
}

fn take_delete_value(
    args: &[String],
    index: &mut usize,
    deletions: &mut Vec<String>,
) -> Result<(), CliError> {
    let value = args
        .get(*index + 1)
        .ok_or_else(|| CliError::new(EXIT_USAGE, "--delete requires a guest path"))?;
    if !value.starts_with('/') {
        return Err(CliError::new(
            EXIT_USAGE,
            "--delete requires an absolute guest path",
        ));
    }
    deletions.push(value.clone());
    *index += 2;
    Ok(())
}

/// Parse command-line arguments (without argv[0]).
pub fn parse_args(args: &[String]) -> Result<Command, CliError> {
    let mut filtered = Vec::new();
    let mut verbose = false;
    let mut ascii = false;
    let mut unicode = false;
    for arg in args {
        match arg.as_str() {
            "--verbose" => verbose = true,
            "--ascii" => ascii = true,
            "--unicode" => unicode = true,
            _ => filtered.push(arg.clone()),
        }
    }
    if ascii && unicode {
        return Err(CliError::new(
            EXIT_USAGE,
            "--ascii and --unicode cannot be combined",
        ));
    }
    let _ = unicode;
    let Some(first) = filtered.first() else {
        return Ok(Command::Tui {
            image: None,
            overlays: Vec::new(),
            ascii,
        });
    };
    match first.as_str() {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" => Ok(Command::Version),
        "list" => {
            if filtered.len() != 1 {
                return Err(CliError::new(EXIT_USAGE, "list takes no other arguments"));
            }
            Ok(Command::List { verbose })
        }
        "verify" => {
            if filtered.len() != 2 || filtered[1].starts_with('-') {
                return Err(CliError::new(EXIT_USAGE, "usage: raven-flash verify IMAGE"));
            }
            Ok(Command::Verify {
                image: PathBuf::from(&filtered[1]),
                verbose,
            })
        }
        "inspect" => {
            if filtered.len() != 2 || filtered[1].starts_with('-') {
                return Err(CliError::new(
                    EXIT_USAGE,
                    "usage: raven-flash inspect IMAGE",
                ));
            }
            Ok(Command::Inspect {
                image: PathBuf::from(&filtered[1]),
                verbose,
            })
        }
        "preview" => {
            if filtered.len() < 2 || filtered[1].starts_with('-') {
                return Err(CliError::new(
                    EXIT_USAGE,
                    "usage: raven-flash preview IMAGE --overlay DIRECTORY",
                ));
            }
            let image = PathBuf::from(&filtered[1]);
            let mut overlays = Vec::new();
            let mut deletions = Vec::new();
            let mut index = 2;
            while index < filtered.len() {
                match filtered[index].as_str() {
                    "--overlay" => {
                        take_overlay_value(&filtered, &mut index, &mut overlays)?;
                    }
                    other if other.starts_with("--overlay=") => {
                        overlays.push(PathBuf::from(&other["--overlay=".len()..]));
                        index += 1;
                    }
                    "--delete" => take_delete_value(&filtered, &mut index, &mut deletions)?,
                    other if other.starts_with("--delete=") => {
                        let value = &other["--delete=".len()..];
                        if !value.starts_with('/') {
                            return Err(CliError::new(
                                EXIT_USAGE,
                                "--delete requires an absolute guest path",
                            ));
                        }
                        deletions.push(value.to_owned());
                        index += 1;
                    }
                    other => {
                        return Err(CliError::new(
                            EXIT_USAGE,
                            format!("unexpected preview argument {other:?}"),
                        ));
                    }
                }
            }
            if overlays.is_empty() && deletions.is_empty() {
                return Err(CliError::new(
                    EXIT_USAGE,
                    "preview requires at least one --overlay DIRECTORY or --delete PATH",
                ));
            }
            Ok(Command::Preview {
                image,
                overlays,
                deletions,
                verbose,
            })
        }
        "compose" => {
            if filtered.len() < 2 || filtered[1].starts_with('-') {
                return Err(CliError::new(
                    EXIT_USAGE,
                    "usage: raven-flash compose IMAGE --overlay DIRECTORY --output OUTPUT",
                ));
            }
            let image = PathBuf::from(&filtered[1]);
            let mut overlays = Vec::new();
            let mut deletions = Vec::new();
            let mut output = None;
            let mut index = 2;
            while index < filtered.len() {
                match filtered[index].as_str() {
                    "--overlay" => {
                        take_overlay_value(&filtered, &mut index, &mut overlays)?;
                    }
                    other if other.starts_with("--overlay=") => {
                        overlays.push(PathBuf::from(&other["--overlay=".len()..]));
                        index += 1;
                    }
                    "--delete" => take_delete_value(&filtered, &mut index, &mut deletions)?,
                    other if other.starts_with("--delete=") => {
                        let value = &other["--delete=".len()..];
                        if !value.starts_with('/') {
                            return Err(CliError::new(
                                EXIT_USAGE,
                                "--delete requires an absolute guest path",
                            ));
                        }
                        deletions.push(value.to_owned());
                        index += 1;
                    }
                    "--output" => {
                        let value = filtered
                            .get(index + 1)
                            .ok_or_else(|| CliError::new(EXIT_USAGE, "--output requires a path"))?;
                        if output.replace(PathBuf::from(value)).is_some() {
                            return Err(CliError::new(EXIT_USAGE, "--output given twice"));
                        }
                        index += 2;
                    }
                    other if other.starts_with("--output=") => {
                        if output
                            .replace(PathBuf::from(&other["--output=".len()..]))
                            .is_some()
                        {
                            return Err(CliError::new(EXIT_USAGE, "--output given twice"));
                        }
                        index += 1;
                    }
                    other => {
                        return Err(CliError::new(
                            EXIT_USAGE,
                            format!("unexpected compose argument {other:?}"),
                        ));
                    }
                }
            }
            if overlays.is_empty() && deletions.is_empty() {
                return Err(CliError::new(
                    EXIT_USAGE,
                    "compose requires at least one --overlay DIRECTORY or --delete PATH",
                ));
            }
            let output = output
                .ok_or_else(|| CliError::new(EXIT_USAGE, "compose requires --output OUTPUT"))?;
            Ok(Command::Compose {
                image,
                overlays,
                deletions,
                output,
                verbose,
            })
        }
        other if other.starts_with('-') => Err(CliError::new(
            EXIT_USAGE,
            format!("unknown option {other:?}"),
        )),
        _ => {
            let image = PathBuf::from(&filtered[0]);
            let mut overlays = Vec::new();
            let mut index = 1;
            while index < filtered.len() {
                match filtered[index].as_str() {
                    "--overlay" => {
                        take_overlay_value(&filtered, &mut index, &mut overlays)?;
                    }
                    other if other.starts_with("--overlay=") => {
                        overlays.push(PathBuf::from(&other["--overlay=".len()..]));
                        index += 1;
                    }
                    other => {
                        return Err(CliError::new(
                            EXIT_USAGE,
                            format!("unexpected argument {other:?}"),
                        ));
                    }
                }
            }
            Ok(Command::Tui {
                image: Some(image),
                overlays,
                ascii,
            })
        }
    }
}

fn compact_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB", "TiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    if unit == "B" {
        format!("{bytes} B")
    } else if value >= 100.0 {
        format!("{value:.0} {unit}")
    } else {
        format!("{value:.1} {unit}")
    }
}

fn sidecar_line(name: &str, state: &SidecarState, path: &Path, verbose: bool) -> String {
    let detail = match state {
        SidecarState::Missing => "not available".to_owned(),
        SidecarState::Verified => {
            if verbose {
                format!("verified ({})", path.display())
            } else {
                "verified".to_owned()
            }
        }
        SidecarState::Mismatch(reason) => format!("MISMATCH: {reason}"),
        SidecarState::Invalid(reason) => format!("INVALID: {reason}"),
    };
    format!("{name:<21} {detail}")
}

/// Format verification classification lines so structural integrity, checksum
/// validation and provenance are never conflated.
pub fn verification_lines(info: &ImageInfo, verbose: bool) -> Vec<String> {
    let report = &info.verification;
    vec![
        format!(
            "Structural integrity  {}",
            if report.structural {
                "VALID (GPT, FAT boot, UFS root)"
            } else {
                "INVALID"
            }
        ),
        sidecar_line(
            "Checksum validation",
            &report.checksum,
            &report.sidecars.checksum,
            verbose,
        ),
        sidecar_line(
            "Manifest consistency",
            &report.manifest,
            &report.sidecars.manifest,
            verbose,
        ),
        format!(
            "Release provenance    unauthenticated ({}); signed provenance is not provided",
            report.provenance
        ),
        format!("Classification        {}", report.classification()),
    ]
}

/// Render inspection output lines.
pub fn inspection_lines(opened: &OpenedImage, verbose: bool) -> Vec<String> {
    let info = &opened.info;
    let mut lines = Vec::new();
    lines.push(format!("Image                 {}", info.path.display()));
    lines.push(format!(
        "Size                  {} bytes ({})",
        info.size,
        human_bytes(info.size)
    ));
    lines.push(format!("SHA-256               {}", info.sha256));
    lines.extend(verification_lines(info, verbose));
    lines.push(String::new());
    lines.push(format!(
        "Operating system      {} {}",
        info.os_name,
        info.os_version.as_deref().unwrap_or("(unknown version)")
    ));
    lines.push(format!(
        "Image profile         {}",
        info.profile.as_deref().unwrap_or("(not declared)")
    ));
    lines.push(format!(
        "Platform              {}",
        info.platform.as_deref().unwrap_or("(not declared)")
    ));
    lines.push(format!(
        "Architecture          {}",
        info.architecture.as_deref().unwrap_or("(not declared)")
    ));
    if let Ok((Some(arch), Some(source))) = raven_overlay::detect_image_arch(opened) {
        lines.push(format!("Derived ELF arch      {arch} (from {source})"));
    }
    lines.push(format!(
        "Kernel revision       {}",
        info.kernel_revision.as_deref().unwrap_or("(not declared)")
    ));
    if verbose {
        lines.push(format!(
            "Source revision       {}",
            info.revision.as_deref().unwrap_or("(not declared)")
        ));
    }
    lines.push(format!("UFS filesystem        {}", info.ufs_version));
    lines.push(String::new());
    lines.push(format!(
        "GPT layout            canonical backup: {}, disk GUID {}",
        info.gpt.canonical_backup, info.gpt.disk_guid
    ));
    for part in &info.gpt.partitions {
        lines.push(format!(
            "  #{} {:<8} {:<5} start LBA {}  sectors {}  offset {}  size {} ({})  type {}",
            part.index,
            part.name,
            part.role.as_str(),
            part.start_lba,
            part.sectors,
            part.start_byte,
            part.size_bytes,
            human_bytes(part.size_bytes),
            part.type_guid
        ));
    }
    lines.push(String::new());
    lines.push(format!(
        "FAT boot partition    {} label={} sector={} B cluster={} sectors total={}",
        info.fat.kind,
        info.fat
            .label
            .as_deref()
            .map(|label| format!("{label:?}"))
            .unwrap_or_else(|| "(none)".into()),
        info.fat.bytes_per_sector,
        info.fat.sectors_per_cluster,
        info.fat.total_sectors
    ));
    lines.push(format!(
        "UFS root partition    {} capacity {} ({}) available {} ({}) free inodes {} of {}",
        info.ufs_version,
        info.root_fs.capacity_bytes,
        human_bytes(info.root_fs.capacity_bytes),
        info.root_fs.available_bytes,
        human_bytes(info.root_fs.available_bytes),
        info.root_fs.free_inodes,
        info.root_fs.total_inodes
    ));
    lines.push(String::new());
    for warning in &info.warnings {
        lines.push(format!("Warning               {warning}"));
    }
    lines
}

/// Format overlay preview lines.
pub fn preview_lines(plan: &Plan, verbose: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if let (Some(arch), Some(source)) = (plan.target_arch, &plan.target_arch_source) {
        lines.push(format!(
            "Target ELF architecture: {arch} (derived from {source})"
        ));
    }
    lines.push(String::new());
    for change in &plan.changes {
        let size = match change.entry {
            EntryKind::Directory => "-".to_owned(),
            _ => compact_bytes(change.size),
        };
        let mut line = format!(
            "{} {:<44} {:>10}  {:<12}",
            change.kind.marker(),
            change.path,
            size,
            change.kind.label()
        );
        if verbose && let Some(index) = change.overlay_index {
            line.push_str(&format!(" overlay #{index}"));
        }
        if let Some(reason) = &change.reason {
            line.push_str(&format!("  {reason}"));
        } else if let Some(note) = &change.note {
            line.push_str(&format!("  ({note})"));
        }
        lines.push(line);
    }
    lines.push(String::new());
    lines.push(format!(
        "Totals: {} added, {} replaced, {} deleted, {} unchanged, {} conflicting, {} invalid",
        plan.count(ChangeKind::Added),
        plan.count(ChangeKind::Replaced),
        plan.count(ChangeKind::Deleted),
        plan.count(ChangeKind::Unchanged),
        plan.count(ChangeKind::Conflicting),
        plan.count(ChangeKind::Invalid)
    ));
    lines.push(format!(
        "Capacity: {} capacity, {} available, {} estimated additional required",
        compact_bytes(plan.space.capacity_bytes),
        compact_bytes(plan.space.available_bytes),
        compact_bytes(plan.space.required_bytes)
    ));
    if plan.space.sufficient {
        lines.push(format!(
            "Remaining after overlay: {} ({} inodes remain)",
            compact_bytes(plan.space.available_bytes - plan.space.required_bytes),
            plan.space
                .free_inodes
                .saturating_sub(plan.space.required_inodes)
        ));
    } else {
        lines.push(format!(
            "INSUFFICIENT SPACE: required {} bytes, available {} bytes, shortage {} bytes; {} inodes required, {} free",
            plan.space.required_bytes,
            plan.space.available_bytes,
            plan.space.shortage_bytes(),
            plan.space.required_inodes,
            plan.space.free_inodes
        ));
    }
    for warning in &plan.warnings {
        lines.push(format!("Warning: {warning}"));
    }
    for missing in &plan.missing_libraries {
        lines.push(format!("Missing library: {missing}"));
    }
    lines
}

fn change_blocking_message(plan: &Plan) -> String {
    let mut reasons = Vec::new();
    for change in &plan.changes {
        if let Some(reason) = &change.reason
            && change.kind.blocks()
        {
            reasons.push(format!(
                "{} ({}): {reason}",
                change.path,
                change.kind.label().to_lowercase()
            ));
        }
    }
    if reasons.is_empty() {
        "overlay contains conflicting or invalid entries".into()
    } else {
        reasons.join("; ")
    }
}

fn space_message(plan: &Plan) -> String {
    format!(
        "insufficient UFS space: required {} bytes, available {} bytes, shortage {} bytes ({} inodes required, {} free)",
        plan.space.required_bytes,
        plan.space.available_bytes,
        plan.space.shortage_bytes(),
        plan.space.required_inodes,
        plan.space.free_inodes
    )
}

fn command_list(verbose: bool) -> Result<(), CliError> {
    let mut log = |line: &str| eprintln!("{line}");
    let devices = raven_flash_core::discover_devices(0, verbose, &mut log)
        .map_err(|error| CliError::new(EXIT_DEVICE, format!("device discovery failed: {error}")))?;
    if devices.is_empty() {
        println!("No eligible removable SD cards.");
    } else {
        for device in &devices {
            println!("{}", device.summary());
            if verbose {
                for line in device.detail_lines() {
                    println!("{line}");
                }
            }
        }
    }
    Ok(())
}

fn command_inspect(image: &Path, verbose: bool) -> Result<(), CliError> {
    let opened = open_image(image).map_err(|error| {
        CliError::new(
            EXIT_VERIFY,
            format!("cannot inspect {}: {error}", image.display()),
        )
    })?;
    for line in inspection_lines(&opened, verbose) {
        println!("{line}");
    }
    Ok(())
}

fn command_verify(image: &Path, verbose: bool) -> Result<(), CliError> {
    let opened = verify_image(image).map_err(|error| {
        CliError::new(
            EXIT_VERIFY,
            format!("verification failed for {}: {error}", image.display()),
        )
    })?;
    for line in inspection_lines(&opened, verbose) {
        println!("{line}");
    }
    println!("UFS filesystem check  clean (read-only fsck passed)");
    if opened.info.verification.checksum == SidecarState::Missing
        || opened.info.verification.manifest == SidecarState::Missing
    {
        println!(
            "Note                  structural integrity passed, but checksum/metadata sidecars are incomplete; deployment will be refused"
        );
    }
    Ok(())
}

fn cli_provenance(plan: &Plan, source_sha256: &str) -> ComposeProvenance {
    let totals = plan.totals();
    ComposeProvenance {
        source_sha256: source_sha256.to_owned(),
        counts: ComposeCounts {
            added: totals.added,
            replaced: totals.replaced,
            deleted: totals.deleted,
            unchanged: totals.unchanged,
            conflicting: totals.conflicting,
            invalid: totals.invalid,
        },
        changes: plan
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
                        (change.kind == ChangeKind::Deleted).then(|| "interactive deletion".into())
                    }),
                reason: change.reason.clone().or_else(|| change.note.clone()),
            })
            .collect(),
    }
}

fn command_preview(
    image: &Path,
    overlays: &[PathBuf],
    deletions: &[String],
    verbose: bool,
) -> Result<(), CliError> {
    let opened = open_image(image).map_err(|error| {
        CliError::new(
            EXIT_VERIFY,
            format!("cannot validate {}: {error}", image.display()),
        )
    })?;
    let plan = plan_image_with_deletions(&opened, overlays, deletions)
        .map_err(|error| CliError::new(EXIT_OVERLAY, format!("overlay error: {error}")))?;
    for line in preview_lines(&plan, verbose) {
        println!("{line}");
    }
    if !plan.space.sufficient {
        return Err(CliError::new(EXIT_SPACE, space_message(&plan)));
    }
    if plan.has_blocking_issues() {
        return Err(CliError::new(EXIT_OVERLAY, change_blocking_message(&plan)));
    }
    Ok(())
}

fn percent_of(done: u64, total: u64) -> Option<u64> {
    let total = std::num::NonZeroU64::new(total)?;
    Some(done.min(total.get()).saturating_mul(100) / total.get())
}

fn command_compose(
    image: &Path,
    overlays: &[PathBuf],
    deletions: &[String],
    output: &Path,
    verbose: bool,
) -> Result<(), CliError> {
    let opened = open_image(image).map_err(|error| {
        CliError::new(
            EXIT_VERIFY,
            format!("cannot validate {}: {error}", image.display()),
        )
    })?;
    let plan = plan_image_with_deletions(&opened, overlays, deletions)
        .map_err(|error| CliError::new(EXIT_OVERLAY, format!("overlay error: {error}")))?;
    if !plan.space.sufficient {
        return Err(CliError::new(EXIT_SPACE, space_message(&plan)));
    }
    if plan.has_blocking_issues() {
        return Err(CliError::new(EXIT_OVERLAY, change_blocking_message(&plan)));
    }
    for warning in &plan.warnings {
        eprintln!("warning: {warning}");
    }
    for missing in &plan.missing_libraries {
        eprintln!("warning: {missing}");
    }
    let mut last = Instant::now();
    let mut last_stage = "";
    let provenance = cli_provenance(&plan, &opened.info.sha256);
    let result = compose_image_with_provenance(
        &opened,
        &plan.mutations,
        Some(&provenance),
        output,
        &mut |sample| {
            if verbose
                && (sample.stage != last_stage
                    || last.elapsed() >= Duration::from_millis(200)
                    || sample.done == sample.total)
            {
                last = Instant::now();
                last_stage = sample.stage;
                if let Some(percent) = percent_of(sample.done, sample.total) {
                    eprintln!(
                        "{}: {}% ({}/{})",
                        sample.stage, percent, sample.done, sample.total
                    );
                } else {
                    eprintln!("{}", sample.stage);
                }
            }
        },
        Some(&AtomicBool::new(false)),
    );
    let result: ComposedImage = match result {
        Ok(result) => result,
        Err(error) => {
            let text = error.to_string();
            let code = if text.contains("disk space")
                || text.contains("UFS space")
                || text.contains("No space")
            {
                EXIT_SPACE
            } else {
                EXIT_ERROR
            };
            return Err(CliError::new(code, format!("composition failed: {error}")));
        }
    };
    println!(
        "Composed image        {} ({})",
        result.output.display(),
        human_bytes(result.size)
    );
    println!("SHA-256               {}", result.sha256);
    println!("Overlay operations    {}", result.mutations);
    println!("Checksum sidecar      {}", result.checksum_path.display());
    println!("Manifest              {}", result.manifest_path.display());
    println!("Classification        developer-modified image (official metadata is not preserved)");
    println!(
        "Original image        unchanged ({})",
        opened.info.path.display()
    );
    Ok(())
}

/// Run a parsed command. Returns an exit code and optional concise error.
pub fn execute(command: Command) -> Result<(), CliError> {
    match command {
        Command::Help => {
            print!("{USAGE}");
            Ok(())
        }
        Command::Version => {
            println!("raven-flash {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Command::List { verbose } => command_list(verbose),
        Command::Inspect { image, verbose } => command_inspect(&image, verbose),
        Command::Verify { image, verbose } => command_verify(&image, verbose),
        Command::Preview {
            image,
            overlays,
            deletions,
            verbose,
        } => command_preview(&image, &overlays, &deletions, verbose),
        Command::Compose {
            image,
            overlays,
            deletions,
            output,
            verbose,
        } => command_compose(&image, &overlays, &deletions, &output, verbose),
        Command::Tui {
            image,
            overlays,
            ascii,
        } => {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                return Err(CliError::new(
                    EXIT_USAGE,
                    "interactive terminal required; use inspect, preview or compose non-interactively",
                ));
            }
            crate::tui::run(crate::tui::Options {
                image,
                overlays,
                ascii,
            })
            .map_err(|error| CliError::new(EXIT_ERROR, error.to_string()))
        }
    }
}

#[cfg(test)]
#[path = "mod_ut.rs"]
mod tests;
