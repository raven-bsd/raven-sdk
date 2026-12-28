// SPDX-License-Identifier: BSD-3-Clause
//! Focused end-to-end test against a copy of a real RavenBSD release image and
//! the tutorial overlay. Run with:
//!   RAVENBSD_IMAGE=/path/to/ravenbsd-release.img cargo test -p raven-sdk-e2e \
//!       --test real_image -- --ignored --nocapture

use raven_image::{BaseEntry, SidecarState, compose_image, open_image, verify_image};
use raven_overlay::{ChangeKind, parse_arch, plan_image};
use raven_sdk_e2e::sha256_file;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

fn copy_with_sidecars(source: &Path, destination_dir: &Path) -> PathBuf {
    let name = source.file_name().unwrap().to_str().unwrap();
    let destination = destination_dir.join(name);
    fs::copy(source, &destination).unwrap();
    let checksum = source.with_file_name(format!("{name}.sha256"));
    let manifest = source.with_extension("manifest.json");
    if checksum.exists() {
        fs::copy(
            &checksum,
            destination.with_file_name(format!("{name}.sha256")),
        )
        .unwrap();
    }
    if manifest.exists() {
        fs::copy(&manifest, destination.with_extension("manifest.json")).unwrap();
    }
    destination
}

#[test]
#[ignore = "requires RAVENBSD_IMAGE pointing to an existing RavenBSD release image"]
fn real_release_image_copy_with_tutorial_overlay() {
    let source = PathBuf::from(
        std::env::var_os("RAVENBSD_IMAGE").expect("set RAVENBSD_IMAGE to a release image"),
    );
    let source_sha = sha256_file(&source);
    let dir = tempfile::tempdir().unwrap();
    let base = copy_with_sidecars(&source, dir.path());
    let base_sha = sha256_file(&base);
    assert_eq!(base_sha, source_sha);
    let tutorial = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tutorial/overlay");
    assert!(
        tutorial.is_dir(),
        "missing tutorial overlay {}",
        tutorial.display()
    );
    assert!(
        tutorial.join("usr/bin/raven-demo").is_file(),
        "missing tutorial binary; run ./tutorial/build-overlay.sh first"
    );

    let opened = open_image(&base).unwrap();
    assert!(opened.info.verification.deployable());
    let plan = plan_image(&opened, std::slice::from_ref(&tutorial)).unwrap();
    assert!(!plan.has_blocking_issues(), "{:?}", plan.changes);
    assert!(plan.target_arch.is_some());
    assert_eq!(
        plan.changes
            .iter()
            .find(|change| change.path == "/usr/bin/raven-demo")
            .unwrap()
            .kind,
        ChangeKind::Added
    );

    let output = dir.path().join("ravenbsd-custom.img");
    let composed = compose_image(
        &opened,
        &plan.mutations,
        &output,
        &mut |_| {},
        Some(&AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(sha256_file(&base), base_sha, "base copy was modified");
    assert_eq!(
        sha256_file(&source),
        source_sha,
        "original source was modified"
    );

    let verified = verify_image(&output).unwrap();
    assert_eq!(verified.info.verification.checksum, SidecarState::Verified);
    assert!(verified.info.verification.developer_modified);
    assert!(!verified.info.verification.official_metadata);
    assert_eq!(verified.info.gpt.partitions, opened.info.gpt.partitions);

    // Independently verify the resulting UFS contents through ufs-core.
    let mut target_fs = verified.base_fs().unwrap();
    let binary = match target_fs.lstat("/usr/bin/raven-demo").unwrap() {
        BaseEntry::Present(attr) => attr,
        BaseEntry::Missing => panic!("tutorial binary missing"),
    };
    assert_eq!(binary.kind, ufs_core::FileType::Regular);
    let source_mode = (fs::metadata(tutorial.join("usr/bin/raven-demo"))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777) as u16;
    assert_ne!(
        binary.mode & 0o111,
        0,
        "tutorial binary must stay executable"
    );
    assert_eq!(binary.mode, source_mode);
    assert_eq!((binary.uid, binary.gid), (0, 0));
    let installed_binary = target_fs.read_regular(&binary).unwrap();
    let source_binary = fs::read(tutorial.join("usr/bin/raven-demo")).unwrap();
    assert_eq!(installed_binary, source_binary);
    assert_eq!(
        parse_arch(&installed_binary).unwrap().machine,
        183,
        "tutorial binary must be AArch64"
    );
    for (path, relative) in [
        ("/etc/raven-demo.conf", "etc/raven-demo.conf"),
        (
            "/usr/share/raven-demo/message.txt",
            "usr/share/raven-demo/message.txt",
        ),
    ] {
        let attr = match target_fs.lstat(path).unwrap() {
            BaseEntry::Present(attr) => attr,
            BaseEntry::Missing => panic!("missing {path}"),
        };
        assert_eq!(attr.uid, 0);
        assert_eq!(attr.gid, 0);
        assert_eq!(
            target_fs.read_regular(&attr).unwrap(),
            fs::read(tutorial.join(relative)).unwrap()
        );
    }
    match target_fs.lstat("/usr/bin/raven-demo-message").unwrap() {
        BaseEntry::Present(attr) => {
            assert_eq!(attr.kind, ufs_core::FileType::Symlink);
            assert_eq!(
                target_fs.read_link(&attr).unwrap(),
                "/usr/share/raven-demo/message.txt"
            );
        }
        BaseEntry::Missing => panic!("tutorial symlink missing"),
    }
    // Base UFS tree is preserved and the official metadata was not copied to output.
    let mut base_fs = opened.base_fs().unwrap();
    match base_fs.lstat("/usr/bin/sh").unwrap() {
        BaseEntry::Present(attr) => {
            let out_attr = match target_fs.lstat("/usr/bin/sh").unwrap() {
                BaseEntry::Present(attr) => attr,
                BaseEntry::Missing => panic!("/usr/bin/sh disappeared"),
            };
            assert_eq!(out_attr.mode, attr.mode);
            assert_eq!(
                target_fs.hash_regular(&out_attr).unwrap(),
                base_fs.hash_regular(&attr).unwrap()
            );
        }
        BaseEntry::Missing => panic!("base /usr/bin/sh missing"),
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&composed.manifest_path).unwrap()).unwrap();
    assert_eq!(manifest["developer_modified"], true);
    let base_manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(base.with_extension("manifest.json")).unwrap()).unwrap();
    assert_eq!(base_manifest["verification"], "passed");
    println!(
        "real image E2E passed: {} bytes, SHA-256 {}, operations {}",
        composed.size, composed.sha256, composed.mutations
    );
}
