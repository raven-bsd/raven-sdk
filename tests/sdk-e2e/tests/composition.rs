//! End-to-end composition, validation and safety integration tests.
// SPDX-License-Identifier: BSD-3-Clause
use raven_flash_core::{DeployRequest, Stage, run_deploy};
use raven_image::{
    BaseEntry, SidecarState, compose_image, load_for_flash, open_image, verify_image,
};
use raven_overlay::{ChangeKind, plan_image};
use raven_sdk_e2e::{
    build_image, elf_bytes, sha256_file, write_official_sidecars, write_overlay_file,
};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::atomic::AtomicBool;

fn sidecar_sha(path: &Path) -> String {
    fs::read_to_string(path.with_extension("manifest.json")).unwrap()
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
