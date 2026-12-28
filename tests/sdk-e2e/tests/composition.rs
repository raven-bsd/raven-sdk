//! End-to-end composition, validation and safety integration tests.
// SPDX-License-Identifier: BSD-3-Clause
use raven_flash_core::{DeployRequest, Stage, run_deploy};
use raven_image::{
    BaseEntry, Mutation, SidecarState, Timespec, compose_image, load_for_flash, open_image,
    verify_image,
};
use raven_overlay::{ChangeKind, plan_image, plan_image_with_deletions};
use raven_sdk_e2e::{
    build_image, elf_bytes, sha256_file, write_official_sidecars, write_overlay_file,
};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use ufs_core::BlockIo;

fn sidecar_sha(path: &Path) -> String {
    fs::read_to_string(path.with_extension("manifest.json")).unwrap()
}

fn checksum_path(path: &Path) -> std::path::PathBuf {
    path.with_file_name(format!(
        "{}.sha256",
        path.file_name().unwrap().to_str().unwrap()
    ))
}

fn add_hard_link(
    image: &Path,
    root_offset: u64,
    root_size: u64,
    parent_path: &str,
    name: &str,
    target_name: &str,
) {
    let disk = raven_image::FileSlice::open(image, root_offset, root_size, true).unwrap();
    let mut ufs = ufs_core::Ufs::mount(disk, ufs_core::MountOptions { read_only: false }).unwrap();
    let mut parent = ufs.root();
    for part in parent_path
        .trim_start_matches('/')
        .split('/')
        .filter(|part| !part.is_empty())
    {
        parent = ufs.lookup(parent, part.as_bytes()).unwrap();
    }
    let target = ufs.lookup(parent, target_name.as_bytes()).unwrap();
    ufs.link(parent, name.as_bytes(), target).unwrap();
    ufs.sync().unwrap();
    let mut disk = ufs.unmount().unwrap();
    disk.flush().unwrap();
    disk.sync().unwrap();
}

fn overlay_dir(name: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(name)).unwrap();
    dir
}

#[test]
fn compose_adds_files_symlinks_empty_dirs_and_preserves_base() {
    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    let base_sha = write_official_sidecars(&fixture);
    let base_manifest = sidecar_sha(&fixture.image);
    let base_checksum = fs::read(fixture.image.with_file_name(format!(
        "{}.sha256",
        fixture.image.file_name().unwrap().to_str().unwrap()
    )))
    .unwrap();
    let base_opened = open_image(&fixture.image).unwrap();
    let base_gpt = base_opened.info.gpt.clone();
    let base_etc = {
        let mut fs = base_opened.base_fs().unwrap();
        match fs.lstat("/etc").unwrap() {
            BaseEntry::Present(attr) => attr,
            BaseEntry::Missing => panic!("base /etc missing"),
        }
    };

    let overlay = overlay_dir("overlay");
    let root = overlay.path().join("overlay");
    write_overlay_file(
        &root,
        "usr/bin/raven-demo",
        b"#!/usr/bin/sh\necho raven-demo\n",
        0o755,
    );
    write_overlay_file(&root, "etc/raven-demo.conf", b"RAVEN_DEMO_MODE=1\n", 0o644);
    // Make the overlay's etc directory different from base to prove existing
    // directory metadata is preserved.
    fs::set_permissions(root.join("etc"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(root.join("var/lib/raven-demo")).unwrap();
    fs::set_permissions(
        root.join("var/lib/raven-demo"),
        fs::Permissions::from_mode(0o750),
    )
    .unwrap();
    symlink("/etc/raven-demo.conf", root.join("usr/bin/raven-demo-link")).unwrap();

    let plan = plan_image(&base_opened, std::slice::from_ref(&root)).unwrap();
    assert_eq!(plan.target_arch.unwrap().machine, 183);
    let by_path = |path: &str| {
        plan.changes
            .iter()
            .find(|change| change.path == path)
            .unwrap()
    };
    assert_eq!(by_path("/usr/bin/raven-demo").kind, ChangeKind::Added);
    assert_eq!(by_path("/etc/raven-demo.conf").kind, ChangeKind::Added);
    assert_eq!(by_path("/etc").kind, ChangeKind::Unchanged);
    assert_eq!(by_path("/usr/bin/raven-demo-link").kind, ChangeKind::Added);
    assert_eq!(by_path("/var/lib/raven-demo").kind, ChangeKind::Added);
    assert!(!plan.has_blocking_issues());

    let output_dir = tempfile::tempdir().unwrap();
    let output = output_dir.path().join("custom.img");
    let mut stages = Vec::new();
    let composed = compose_image(
        &base_opened,
        &plan.mutations,
        &output,
        &mut |sample| stages.push(sample.stage),
        Some(&AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(composed.output, output);
    assert_eq!(composed.sha256, sha256_file(&output));
    assert!(!stages.is_empty());

    // Original image and its official metadata are untouched.
    assert_eq!(sha256_file(&fixture.image), base_sha);
    assert_eq!(sidecar_sha(&fixture.image), base_manifest);
    assert_eq!(
        fs::read(fixture.image.with_file_name(format!(
            "{}.sha256",
            fixture.image.file_name().unwrap().to_str().unwrap()
        )))
        .unwrap(),
        base_checksum
    );

    // Output classification and deployability.
    let verified = verify_image(&output).unwrap();
    assert_eq!(verified.info.verification.checksum, SidecarState::Verified);
    assert_eq!(verified.info.verification.manifest, SidecarState::Verified);
    assert!(verified.info.verification.developer_modified);
    assert!(!verified.info.verification.official_metadata);
    assert_eq!(
        verified.info.verification.classification(),
        "developer-modified image"
    );
    assert!(verified.info.verification.deployable());
    let flash = load_for_flash(&output).unwrap();
    assert_eq!(flash.bytes.len() as u64, composed.size);
    assert_eq!(flash.info.sha256, composed.sha256);
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&composed.manifest_path).unwrap()).unwrap();
    assert_eq!(manifest["kind"], "raven-sdk-composed-image");
    assert_eq!(manifest["developer_modified"], true);
    assert_eq!(manifest["official"], false);
    assert_eq!(manifest["base_sha256"], base_sha);

    // GPT geometry, size and FAT boot contents are unchanged.
    assert_eq!(verified.info.size, base_opened.info.size);
    assert_eq!(verified.info.gpt.partitions, base_gpt.partitions);
    let base_boot = fs::read(&fixture.image).unwrap();
    let output_bytes = fs::read(&output).unwrap();
    let boot_start = base_opened.info.boot.start_byte as usize;
    let boot_end = boot_start + base_opened.info.boot.size_bytes as usize;
    assert_eq!(
        base_boot[boot_start..boot_end],
        output_bytes[boot_start..boot_end]
    );

    // Independent read-back through the pinned UFS reader.
    let mut fs = verified.base_fs().unwrap();
    let script = match fs.lstat("/usr/bin/raven-demo").unwrap() {
        BaseEntry::Present(attr) => attr,
        BaseEntry::Missing => panic!("script missing"),
    };
    assert_eq!(script.mode, 0o755);
    assert_eq!((script.uid, script.gid), (0, 0));
    assert_eq!(
        fs.read_regular(&script).unwrap(),
        b"#!/usr/bin/sh\necho raven-demo\n"
    );
    let conf = match fs.lstat("/etc/raven-demo.conf").unwrap() {
        BaseEntry::Present(attr) => attr,
        BaseEntry::Missing => panic!("conf missing"),
    };
    assert_eq!(conf.mode, 0o644);
    assert_eq!(fs.read_regular(&conf).unwrap(), b"RAVEN_DEMO_MODE=1\n");
    match fs.lstat("/usr/bin/raven-demo-link").unwrap() {
        BaseEntry::Present(attr) => {
            assert_eq!(attr.kind, ufs_core::FileType::Symlink);
            assert_eq!(fs.read_link(&attr).unwrap(), "/etc/raven-demo.conf");
        }
        BaseEntry::Missing => panic!("symlink missing"),
    }
    match fs.lstat("/var/lib/raven-demo").unwrap() {
        BaseEntry::Present(attr) => {
            assert_eq!(attr.kind, ufs_core::FileType::Directory);
            assert_eq!(attr.mode, 0o750);
            assert_eq!((attr.uid, attr.gid), (0, 0));
        }
        BaseEntry::Missing => panic!("empty dir missing"),
    }
    match fs.lstat("/etc").unwrap() {
        BaseEntry::Present(attr) => {
            assert_eq!(
                attr.mode, base_etc.mode,
                "existing directory metadata changed"
            );
            assert_eq!(attr.uid, base_etc.uid);
            assert_eq!(attr.gid, base_etc.gid);
        }
        BaseEntry::Missing => panic!("etc missing"),
    }
    // No hidden temporary files remain next to the published output.
    let leftovers: Vec<_> = fs::read_dir(output_dir.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.') || name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
}

#[test]
fn replacements_conflicts_and_overlay_order() {
    let fixture = build_image(8 * 1024 * 1024, 183, |host| {
        write_overlay_file(host, "etc/existing.conf", b"old\n", 0o644);
    });
    write_official_sidecars(&fixture);
    let base = open_image(&fixture.image).unwrap();
    let first = overlay_dir("first");
    write_overlay_file(
        &first.path().join("first"),
        "etc/existing.conf",
        b"first\n",
        0o644,
    );
    let second = overlay_dir("second");
    write_overlay_file(
        &second.path().join("second"),
        "etc/existing.conf",
        b"second\n",
        0o644,
    );
    let first_root = first.path().join("first");
    let second_root = second.path().join("second");

    let plan = plan_image(&base, &[first_root.clone(), second_root.clone()]).unwrap();
    let change = plan
        .changes
        .iter()
        .find(|change| change.path == "/etc/existing.conf")
        .unwrap();
    assert_eq!(change.kind, ChangeKind::Replaced);
    assert_eq!(change.overlay_index, Some(2));
    assert!(!plan.has_blocking_issues());
    let out_dir = tempfile::tempdir().unwrap();
    let out = out_dir.path().join("ordered.img");
    compose_image(
        &base,
        &plan.mutations,
        &out,
        &mut |_| {},
        Some(&AtomicBool::new(false)),
    )
    .unwrap();
    let out_fs = open_image(&out).unwrap();
    let mut fs = out_fs.base_fs().unwrap();
    let attr = match fs.lstat("/etc/existing.conf").unwrap() {
        BaseEntry::Present(attr) => attr,
        BaseEntry::Missing => panic!("replacement missing"),
    };
    assert_eq!(fs.read_regular(&attr).unwrap(), b"second\n");

    // Reverse order deterministically changes the winner.
    let reversed = plan_image(&base, &[second_root, first_root]).unwrap();
    let out_rev = out_dir.path().join("reversed.img");
    compose_image(
        &base,
        &reversed.mutations,
        &out_rev,
        &mut |_| {},
        Some(&AtomicBool::new(false)),
    )
    .unwrap();
    let mut fs = open_image(&out_rev).unwrap().base_fs().unwrap();
    let attr = match fs.lstat("/etc/existing.conf").unwrap() {
        BaseEntry::Present(attr) => attr,
        BaseEntry::Missing => panic!("replacement missing"),
    };
    assert_eq!(fs.read_regular(&attr).unwrap(), b"first\n");

    // A file where the base has a directory is a conflict.
    let conflict = overlay_dir("conflict");
    write_overlay_file(
        &conflict.path().join("conflict"),
        "usr",
        b"not a dir\n",
        0o644,
    );
    let conflicted = plan_image(&base, &[conflict.path().join("conflict")]).unwrap();
    assert!(conflicted.has_blocking_issues());
    assert!(
        conflicted
            .changes
            .iter()
            .any(|change| change.path == "/usr" && change.kind == ChangeKind::Conflicting)
    );
    let cancel = AtomicBool::new(false);
    let error = run_deploy(
        &DeployRequest {
            image: fixture.image.clone(),
            overlays: vec![conflict.path().join("conflict")],
            deletions: Vec::new(),
            output: Some(out_dir.path().join("should-not-exist.img")),
            flash: false,
            device: None,
        },
        &cancel,
        &mut |_| {},
    )
    .unwrap_err();
    assert!(error.to_string().contains("overlay cannot be applied"));
    assert!(!out_dir.path().join("should-not-exist.img").exists());

    // Conflicting types between two overlays.
    let a = overlay_dir("a");
    write_overlay_file(&a.path().join("a"), "opt/tool/a", b"a\n", 0o644);
    let b = overlay_dir("b");
    write_overlay_file(&b.path().join("b"), "opt/tool", b"file\n", 0o644);
    let conflict_type = plan_image(&base, &[a.path().join("a"), b.path().join("b")]).unwrap();
    assert!(
        conflict_type
            .changes
            .iter()
            .any(|change| change.path == "/opt/tool" && change.kind == ChangeKind::Conflicting)
    );
}

#[test]
fn elf_architecture_is_derived_from_the_selected_target() {
    let fixture_aarch64 = build_image(8 * 1024 * 1024, 183, |_| {});
    let base_a = open_image(&fixture_aarch64.image).unwrap();
    let overlay = overlay_dir("elf");
    let root = overlay.path().join("elf");
    std::fs::create_dir_all(root.join("usr/bin")).unwrap();
    std::fs::write(root.join("usr/bin/foreign"), elf_bytes(62, &[])).unwrap();
    let plan = plan_image(&base_a, &[root]).unwrap();
    assert_eq!(plan.target_arch.unwrap().machine, 183);
    let foreign = plan
        .changes
        .iter()
        .find(|change| change.path == "/usr/bin/foreign")
        .unwrap();
    assert_eq!(foreign.kind, ChangeKind::Invalid);
    assert!(foreign.reason.as_deref().unwrap().contains("mismatch"));

    // The same overlay binary is valid for an x86_64 target image.
    let fixture_x86 = build_image(8 * 1024 * 1024, 62, |_| {});
    let base_x = open_image(&fixture_x86.image).unwrap();
    let plan_x = plan_image(&base_x, &[overlay.path().join("elf")]).unwrap();
    assert_eq!(plan_x.target_arch.unwrap().machine, 62);
    let accepted = plan_x
        .changes
        .iter()
        .find(|change| change.path == "/usr/bin/foreign")
        .unwrap();
    assert_eq!(accepted.kind, ChangeKind::Added);
    assert!(!plan_x.has_blocking_issues());

    // Reverse mismatch: AArch64 binary in an x86_64 target image.
    let overlay_rev = overlay_dir("rev");
    let root_rev = overlay_rev.path().join("rev");
    std::fs::create_dir_all(root_rev.join("usr/bin")).unwrap();
    std::fs::write(root_rev.join("usr/bin/aarch64"), elf_bytes(183, &[])).unwrap();
    let plan_rev = plan_image(&base_x, &[root_rev]).unwrap();
    assert!(
        plan_rev
            .changes
            .iter()
            .any(|change| change.path == "/usr/bin/aarch64" && change.kind == ChangeKind::Invalid)
    );
}

#[test]
fn missing_dynamic_libraries_are_reported_when_determinable() {
    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    let base = open_image(&fixture.image).unwrap();
    let overlay = overlay_dir("deps");
    let root = overlay.path().join("deps");
    std::fs::create_dir_all(root.join("usr/bin")).unwrap();
    std::fs::write(
        root.join("usr/bin/app"),
        elf_bytes(183, &["libc.so.1", "libmissing.so.1"]),
    )
    .unwrap();
    write_overlay_file(&root, "usr/lib/libc.so.1", b"stub", 0o644);
    let plan = plan_image(&base, &[root]).unwrap();
    let missing = plan.missing_libraries.join("\n");
    assert!(missing.contains("libmissing.so.1"), "{missing}");
    assert!(
        !missing.contains("/usr/bin/app: missing dynamic library libc.so.1"),
        "{missing}"
    );
    // Missing libraries are reported as warnings, not composition blockers.
    assert!(!plan.has_blocking_issues());
}

#[test]
fn insufficient_ufs_space_is_reported_before_composition() {
    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    write_official_sidecars(&fixture);
    let base = open_image(&fixture.image).unwrap();
    let overlay = overlay_dir("huge");
    let root = overlay.path().join("huge");
    write_overlay_file(&root, "opt/huge.bin", &vec![0x5a; 16 * 1024 * 1024], 0o644);
    let plan = plan_image(&base, std::slice::from_ref(&root)).unwrap();
    assert!(!plan.space.sufficient);
    assert!(plan.space.shortage_bytes() > 0);
    assert!(plan.space.required_bytes > plan.space.available_bytes);
    let out_dir = tempfile::tempdir().unwrap();
    let output = out_dir.path().join("too-big.img");
    let cancel = AtomicBool::new(false);
    let error = run_deploy(
        &DeployRequest {
            image: fixture.image.clone(),
            overlays: vec![root],
            deletions: Vec::new(),
            output: Some(output.clone()),
            flash: false,
            device: None,
        },
        &cancel,
        &mut |_| {},
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("insufficient UFS space"), "{error}");
    assert!(error.contains("required"), "{error}");
    assert!(error.contains("available"), "{error}");
    assert!(!output.exists());
    assert!(fs::read_dir(out_dir.path()).unwrap().next().is_none());
}

#[test]
fn cancellation_existing_output_and_interrupted_runs_leave_no_success() {
    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    let base = open_image(&fixture.image).unwrap();
    let overlay = overlay_dir("cancel");
    write_overlay_file(
        &overlay.path().join("cancel"),
        "etc/cancel.conf",
        b"x\n",
        0o644,
    );
    let plan = plan_image(&base, &[overlay.path().join("cancel")]).unwrap();
    let out_dir = tempfile::tempdir().unwrap();
    let output = out_dir.path().join("cancelled.img");
    let cancel = AtomicBool::new(true);
    let error =
        compose_image(&base, &plan.mutations, &output, &mut |_| {}, Some(&cancel)).unwrap_err();
    assert!(error.to_string().contains("cancelled"));
    assert!(!output.exists());
    assert!(fs::read_dir(out_dir.path()).unwrap().next().is_none());

    let existing = out_dir.path().join("existing.img");
    fs::write(&existing, b"keep me").unwrap();
    let error = compose_image(
        &base,
        &plan.mutations,
        &existing,
        &mut |_| {},
        Some(&AtomicBool::new(false)),
    )
    .unwrap_err();
    assert!(error.to_string().contains("already exists"));
    assert_eq!(fs::read(&existing).unwrap(), b"keep me");

    let cancel = AtomicBool::new(true);
    let error = run_deploy(
        &DeployRequest {
            image: fixture.image.clone(),
            overlays: vec![overlay.path().join("cancel")],
            deletions: Vec::new(),
            output: Some(out_dir.path().join("pipeline.img")),
            flash: false,
            device: None,
        },
        &cancel,
        &mut |_| {},
    )
    .unwrap_err();
    assert!(error.to_string().contains("cancelled"));
    assert!(!out_dir.path().join("pipeline.img").exists());
}

#[test]
fn unsupported_special_files_and_escaping_symlinks_are_invalid() {
    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    let base = open_image(&fixture.image).unwrap();
    let overlay = overlay_dir("special");
    let root = overlay.path().join("special");
    fs::create_dir_all(root.join("usr/bin")).unwrap();
    let _listener = std::os::unix::net::UnixListener::bind(root.join("usr/bin/sock")).unwrap();
    symlink("../../../etc/passwd", root.join("usr/bin/escape")).unwrap();
    let plan = plan_image(&base, &[root]).unwrap();
    assert!(plan.has_blocking_issues());
    let socket = plan
        .changes
        .iter()
        .find(|change| change.path == "/usr/bin/sock")
        .unwrap();
    assert_eq!(socket.kind, ChangeKind::Invalid);
    let escape = plan
        .changes
        .iter()
        .find(|change| change.path == "/usr/bin/escape")
        .unwrap();
    assert_eq!(escape.kind, ChangeKind::Invalid);
    assert!(escape.reason.as_deref().unwrap().contains("escapes"));
}

#[test]
fn pipeline_save_reports_progress_and_writes_developer_metadata() {
    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    let base_sha = write_official_sidecars(&fixture);
    let overlay = overlay_dir("pipe");
    write_overlay_file(
        &overlay.path().join("pipe"),
        "etc/pipe.conf",
        b"pipe\n",
        0o644,
    );
    let out_dir = tempfile::tempdir().unwrap();
    let output = out_dir.path().join("saved.img");
    let mut progress = Vec::new();
    let result = run_deploy(
        &DeployRequest {
            image: fixture.image.clone(),
            overlays: vec![overlay.path().join("pipe")],
            deletions: Vec::new(),
            output: Some(output.clone()),
            flash: false,
            device: None,
        },
        &AtomicBool::new(false),
        &mut |sample| progress.push(sample),
    )
    .unwrap();
    assert_eq!(result.image_path, output);
    assert!(!result.flashed);
    assert!(result.composed.is_some());
    assert!(
        progress
            .iter()
            .any(|sample| sample.stage == Stage::PreparingImage)
    );
    assert!(
        progress
            .iter()
            .any(|sample| sample.stage == Stage::ApplyingOverlay)
    );
    assert!(
        progress
            .iter()
            .any(|sample| sample.stage == Stage::VerifyingImage)
    );
    assert_eq!(progress.last().unwrap().stage, Stage::Complete);
    assert_eq!(sha256_file(&fixture.image), base_sha);
    let out = open_image(&output).unwrap();
    assert!(out.info.verification.developer_modified);
    assert!(out.info.verification.deployable());

    // Mutating actions need a real target and an explicit overlay.
    let no_work = DeployRequest {
        image: fixture.image.clone(),
        overlays: Vec::new(),
        deletions: Vec::new(),
        output: None,
        flash: false,
        device: None,
    };
    assert!(run_deploy(&no_work, &AtomicBool::new(false), &mut |_| {}).is_err());
    let mut no_overlay_save = no_work.clone();
    no_overlay_save.output = Some(out_dir.path().join("nope.img"));
    assert!(run_deploy(&no_overlay_save, &AtomicBool::new(false), &mut |_| {}).is_err());
    let flash_without_device = DeployRequest {
        image: fixture.image.clone(),
        overlays: Vec::new(),
        deletions: Vec::new(),
        output: None,
        flash: true,
        device: None,
    };
    assert!(run_deploy(&flash_without_device, &AtomicBool::new(false), &mut |_| {}).is_err());
}

#[test]
fn explicit_mutations_replace_symlink_with_regular_file() {
    let fixture = build_image(8 * 1024 * 1024, 183, |host| {
        std::fs::create_dir_all(host.join("etc")).unwrap();
        symlink("/etc/os-release", host.join("etc/current")).unwrap();
    });
    let base = open_image(&fixture.image).unwrap();
    let overlay = overlay_dir("swap");
    write_overlay_file(
        &overlay.path().join("swap"),
        "etc/current",
        b"replaced symlink\n",
        0o640,
    );
    let plan = plan_image(&base, &[overlay.path().join("swap")]).unwrap();
    let change = plan
        .changes
        .iter()
        .find(|change| change.path == "/etc/current")
        .unwrap();
    assert_eq!(change.kind, ChangeKind::Replaced);
    let out_dir = tempfile::tempdir().unwrap();
    let output = out_dir.path().join("swapped.img");
    compose_image(
        &base,
        &plan.mutations,
        &output,
        &mut |_| {},
        Some(&AtomicBool::new(false)),
    )
    .unwrap();
    let mut fs = open_image(&output).unwrap().base_fs().unwrap();
    let attr = match fs.lstat("/etc/current").unwrap() {
        BaseEntry::Present(attr) => attr,
        BaseEntry::Missing => panic!("missing"),
    };
    assert_eq!(attr.kind, ufs_core::FileType::Regular);
    assert_eq!(attr.mode, 0o640);
    assert_eq!(fs.read_regular(&attr).unwrap(), b"replaced symlink\n");
}

#[test]
fn manifests_are_excluded_and_removals_cannot_be_silently_dropped() {
    let fixture = build_image(8 * 1024 * 1024, 183, |host| {
        write_overlay_file(host, "etc/obsolete.conf", b"old\n", 0o644);
    });
    write_official_sidecars(&fixture);
    let base = open_image(&fixture.image).unwrap();
    let overlay = overlay_dir("manifest");
    let root = overlay.path().join("manifest");
    write_overlay_file(&root, "etc/added.conf", b"added\n", 0o644);
    fs::write(root.join(".raven-overlay.toml"), "version = 1\n").unwrap();

    let plan = plan_image(&base, std::slice::from_ref(&root)).unwrap();
    assert!(!plan.has_blocking_issues());
    assert!(
        plan.changes
            .iter()
            .all(|change| change.path != "/.raven-overlay.toml"),
        "manifest metadata leaked into guest changes"
    );
    let out_dir = tempfile::tempdir().unwrap();
    let output = out_dir.path().join("manifest.img");
    compose_image(
        &base,
        &plan.mutations,
        &output,
        &mut |_| {},
        Some(&AtomicBool::new(false)),
    )
    .unwrap();
    let mut guest = open_image(&output).unwrap().base_fs().unwrap();
    assert_eq!(
        guest.lstat("/.raven-overlay.toml").unwrap(),
        BaseEntry::Missing
    );
    assert!(matches!(
        guest.lstat("/etc/added.conf").unwrap(),
        BaseEntry::Present(_)
    ));

    fs::write(
        root.join(".raven-overlay.toml"),
        r#"version = 1

[remove]
files = [
    "/etc/obsolete.conf",
    "/usr/local/bin/old-app",
    "/var/db/hello/old.db",
]

directories = [
    "/usr/local/share/old-app",
]
"#,
    )
    .unwrap();
    let plan = plan_image_with_deletions(&base, std::slice::from_ref(&root), &[]).unwrap();
    assert!(!plan.has_blocking_issues());
    assert_eq!(plan.deleted_count(), 1);
    assert!(
        plan.changes
            .iter()
            .any(|change| change.path == "/etc/obsolete.conf"
                && change.kind == ChangeKind::Deleted)
    );
    let declared = out_dir.path().join("declared.img");
    let result = run_deploy(
        &DeployRequest {
            image: fixture.image.clone(),
            overlays: vec![root.clone()],
            deletions: Vec::new(),
            output: Some(declared.clone()),
            flash: false,
            device: None,
        },
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert!(!result.flashed);
    let mut guest = open_image(&declared).unwrap().base_fs().unwrap();
    assert!(matches!(
        guest.lstat("/etc/obsolete.conf").unwrap(),
        BaseEntry::Missing
    ));
    assert!(matches!(
        guest.lstat("/etc/added.conf").unwrap(),
        BaseEntry::Present(_)
    ));
    assert!(matches!(
        guest.lstat("/.raven-overlay.toml").unwrap(),
        BaseEntry::Missing
    ));
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(declared.with_extension("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["composition"]["schema"], 1);
    assert_eq!(manifest["composition"]["counts"]["deleted"], 1);
    assert_eq!(manifest["composition"]["counts"]["added"], 1);

    // Invalid and symlinked manifests are rejected rather than ignored.
    fs::write(root.join(".raven-overlay.toml"), "version = 2\n").unwrap();
    assert!(plan_image(&base, std::slice::from_ref(&root)).is_err());
    fs::remove_file(root.join(".raven-overlay.toml")).unwrap();
    fs::write(root.join("not-a-manifest.toml"), "version = 1\n").unwrap();
    symlink(
        root.join("not-a-manifest.toml"),
        root.join(".raven-overlay.toml"),
    )
    .unwrap();
    assert!(plan_image(&base, std::slice::from_ref(&root)).is_err());
}

#[test]
fn explicit_removals_delete_files_symlinks_and_empty_directories() {
    let fixture = build_image(8 * 1024 * 1024, 183, |host| {
        write_overlay_file(host, "etc/keep.conf", b"keep\n", 0o644);
        write_overlay_file(host, "etc/obsolete.conf", b"old\n", 0o600);
        fs::create_dir_all(host.join("var/empty")).unwrap();
        fs::create_dir_all(host.join("var/nonempty")).unwrap();
        fs::write(host.join("var/nonempty/child"), b"child\n").unwrap();
        symlink("/etc/keep.conf", host.join("etc/link")).unwrap();
    });
    let probe = open_image(&fixture.image).unwrap();
    add_hard_link(
        &fixture.image,
        probe.root_offset(),
        probe.root_size(),
        "/etc",
        "obsolete-hard.conf",
        "obsolete.conf",
    );
    let base_sha = write_official_sidecars(&fixture);
    let base_manifest = sidecar_sha(&fixture.image);
    let base_checksum = fs::read(checksum_path(&fixture.image)).unwrap();
    let base = open_image(&fixture.image).unwrap();
    let base_gpt = base.info.gpt.clone();

    let mutations = vec![
        Mutation::Unlink {
            target: "/etc/obsolete.conf".into(),
            expected: ufs_core::FileType::Regular,
        },
        Mutation::Unlink {
            target: "/etc/link".into(),
            expected: ufs_core::FileType::Symlink,
        },
        Mutation::Rmdir {
            target: "/var/empty".into(),
            expected: ufs_core::FileType::Directory,
        },
    ];
    let out_dir = tempfile::tempdir().unwrap();
    let output = out_dir.path().join("removed.img");
    let composed = compose_image(
        &base,
        &mutations,
        &output,
        &mut |_| {},
        Some(&AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(composed.mutations, 3);
    assert_eq!(sha256_file(&fixture.image), base_sha);
    assert_eq!(sidecar_sha(&fixture.image), base_manifest);
    assert_eq!(
        fs::read(checksum_path(&fixture.image)).unwrap(),
        base_checksum
    );

    let verified = verify_image(&output).unwrap();
    assert_eq!(verified.info.gpt.partitions, base_gpt.partitions);
    let base_boot = fs::read(&fixture.image).unwrap();
    let output_bytes = fs::read(&output).unwrap();
    let boot_start = base.info.boot.start_byte as usize;
    let boot_end = boot_start + base.info.boot.size_bytes as usize;
    assert_eq!(
        base_boot[boot_start..boot_end],
        output_bytes[boot_start..boot_end]
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&composed.manifest_path).unwrap()).unwrap();
    assert_eq!(manifest["overlay_operations"], 3);

    let mut guest = verified.base_fs().unwrap();
    assert_eq!(
        guest.lstat("/etc/obsolete.conf").unwrap(),
        BaseEntry::Missing
    );
    assert_eq!(guest.lstat("/etc/link").unwrap(), BaseEntry::Missing);
    assert_eq!(guest.lstat("/var/empty").unwrap(), BaseEntry::Missing);
    let hard = match guest.lstat("/etc/obsolete-hard.conf").unwrap() {
        BaseEntry::Present(attr) => attr,
        BaseEntry::Missing => panic!("remaining hard link missing"),
    };
    assert_eq!(hard.nlink, 1);
    assert_eq!(guest.read_regular(&hard).unwrap(), b"old\n");
    let keep = match guest.lstat("/etc/keep.conf").unwrap() {
        BaseEntry::Present(attr) => attr,
        BaseEntry::Missing => panic!("symlink target missing"),
    };
    assert_eq!(guest.read_regular(&keep).unwrap(), b"keep\n");
    let nonempty = match guest.lstat("/var/nonempty").unwrap() {
        BaseEntry::Present(attr) => attr,
        BaseEntry::Missing => panic!("unrelated directory missing"),
    };
    assert_eq!(nonempty.kind, ufs_core::FileType::Directory);
    let child = match guest.lstat("/var/nonempty/child").unwrap() {
        BaseEntry::Present(attr) => attr,
        BaseEntry::Missing => panic!("unrelated file missing"),
    };
    assert_eq!(guest.read_regular(&child).unwrap(), b"child\n");
}

#[test]
fn invalid_removals_fail_without_publication() {
    let fixture = build_image(8 * 1024 * 1024, 183, |host| {
        write_overlay_file(host, "etc/file.conf", b"file\n", 0o644);
        fs::create_dir_all(host.join("var/empty")).unwrap();
        fs::create_dir_all(host.join("var/nonempty")).unwrap();
        fs::write(host.join("var/nonempty/child"), b"child\n").unwrap();
        symlink("/etc", host.join("var/linkdir")).unwrap();
    });
    let base_sha = write_official_sidecars(&fixture);
    let base = open_image(&fixture.image).unwrap();
    let out_dir = tempfile::tempdir().unwrap();
    let cases = vec![
        (
            "wrong-unlink-type",
            Mutation::Unlink {
                target: "/var/empty".into(),
                expected: ufs_core::FileType::Regular,
            },
            "directory",
        ),
        (
            "wrong-rmdir-type",
            Mutation::Rmdir {
                target: "/etc/file.conf".into(),
                expected: ufs_core::FileType::Directory,
            },
            "expected directory",
        ),
        (
            "wrong-expected-rmdir",
            Mutation::Rmdir {
                target: "/var/empty".into(),
                expected: ufs_core::FileType::Regular,
            },
            "expected type",
        ),
        (
            "symlink-parent",
            Mutation::Unlink {
                target: "/var/linkdir/file.conf".into(),
                expected: ufs_core::FileType::Regular,
            },
            "not a directory",
        ),
        (
            "nonempty-directory",
            Mutation::Rmdir {
                target: "/var/nonempty".into(),
                expected: ufs_core::FileType::Directory,
            },
            "not empty",
        ),
        (
            "traversal",
            Mutation::Unlink {
                target: "/etc/../etc/file.conf".into(),
                expected: ufs_core::FileType::Regular,
            },
            "traversal",
        ),
        (
            "relative",
            Mutation::Unlink {
                target: "etc/file.conf".into(),
                expected: ufs_core::FileType::Regular,
            },
            "absolute",
        ),
        (
            "root-unlink",
            Mutation::Unlink {
                target: "/".into(),
                expected: ufs_core::FileType::Regular,
            },
            "root",
        ),
        (
            "root-rmdir",
            Mutation::Rmdir {
                target: "/".into(),
                expected: ufs_core::FileType::Directory,
            },
            "root",
        ),
        (
            "missing",
            Mutation::Unlink {
                target: "/etc/missing.conf".into(),
                expected: ufs_core::FileType::Regular,
            },
            "does not exist",
        ),
    ];
    for (name, mutation, needle) in cases {
        let output = out_dir.path().join(format!("{name}.img"));
        let error = compose_image(
            &base,
            std::slice::from_ref(&mutation),
            &output,
            &mut |_| {},
            Some(&AtomicBool::new(false)),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(needle),
            "{name}: expected {needle:?} in error {error:?}"
        );
        assert!(!output.exists(), "{name}: published output");
        assert!(
            !checksum_path(&output).exists(),
            "{name}: published checksum"
        );
        assert!(
            !output.with_extension("manifest.json").exists(),
            "{name}: published manifest"
        );
    }
    assert!(fs::read_dir(out_dir.path()).unwrap().next().is_none());
    assert_eq!(sha256_file(&fixture.image), base_sha);
    let mut guest = open_image(&fixture.image).unwrap().base_fs().unwrap();
    assert!(matches!(
        guest.lstat("/etc/file.conf").unwrap(),
        BaseEntry::Present(_)
    ));
    assert!(matches!(
        guest.lstat("/var/empty").unwrap(),
        BaseEntry::Present(_)
    ));
}

#[test]
fn verification_uses_final_state_for_replacement_and_subtree_removal() {
    let fixture = build_image(8 * 1024 * 1024, 183, |host| {
        write_overlay_file(host, "etc/replace.conf", b"old\n", 0o600);
        write_overlay_file(host, "var/subtree/child", b"child\n", 0o644);
        fs::create_dir_all(host.join("var/subtree/empty")).unwrap();
    });
    write_official_sidecars(&fixture);
    let base = open_image(&fixture.image).unwrap();
    let source_dir = tempfile::tempdir().unwrap();
    let replacement = source_dir.path().join("replace.conf");
    fs::write(&replacement, b"new content\n").unwrap();
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o640)).unwrap();
    let replacement_sha = sha256_file(&replacement);
    let mutations = vec![
        Mutation::Unlink {
            target: "/etc/replace.conf".into(),
            expected: ufs_core::FileType::Regular,
        },
        Mutation::PutFile {
            target: "/etc/replace.conf".into(),
            host: replacement,
            mode: 0o640,
            uid: 0,
            gid: 0,
            mtime: Timespec::default(),
            expected_size: 12,
            expected_sha256: replacement_sha,
        },
        Mutation::Unlink {
            target: "/var/subtree/child".into(),
            expected: ufs_core::FileType::Regular,
        },
        Mutation::Rmdir {
            target: "/var/subtree/empty".into(),
            expected: ufs_core::FileType::Directory,
        },
        Mutation::Rmdir {
            target: "/var/subtree".into(),
            expected: ufs_core::FileType::Directory,
        },
        Mutation::Mkdir {
            target: "/var/transient".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: Timespec::default(),
        },
        Mutation::Rmdir {
            target: "/var/transient".into(),
            expected: ufs_core::FileType::Directory,
        },
    ];
    let out_dir = tempfile::tempdir().unwrap();
    let output = out_dir.path().join("final-state.img");
    compose_image(
        &base,
        &mutations,
        &output,
        &mut |_| {},
        Some(&AtomicBool::new(false)),
    )
    .unwrap();
    let verified = verify_image(&output).unwrap();
    let mut guest = verified.base_fs().unwrap();
    let replaced = match guest.lstat("/etc/replace.conf").unwrap() {
        BaseEntry::Present(attr) => attr,
        BaseEntry::Missing => panic!("replacement missing"),
    };
    assert_eq!(guest.read_regular(&replaced).unwrap(), b"new content\n");
    assert_eq!(guest.lstat("/var/subtree").unwrap(), BaseEntry::Missing);
    assert_eq!(guest.lstat("/var/transient").unwrap(), BaseEntry::Missing);
}
