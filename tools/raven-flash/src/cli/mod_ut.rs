// SPDX-License-Identifier: BSD-3-Clause
use super::*;
use raven_sdk_e2e::{build_image, write_official_sidecars, write_overlay_file};
use std::fs;

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

#[test]
fn parses_tui_modes_and_noninteractive_commands() {
    assert_eq!(
        parse_args(&[]).unwrap(),
        Command::Tui {
            image: None,
            overlays: Vec::new(),
            ascii: false
        }
    );
    assert_eq!(
        parse_args(&args(&["image.img"])).unwrap(),
        Command::Tui {
            image: Some(PathBuf::from("image.img")),
            overlays: Vec::new(),
            ascii: false
        }
    );
    assert_eq!(
        parse_args(&args(&["image.img", "--overlay", "one", "--overlay=two"])).unwrap(),
        Command::Tui {
            image: Some(PathBuf::from("image.img")),
            overlays: vec![PathBuf::from("one"), PathBuf::from("two")],
            ascii: false
        }
    );
    assert_eq!(
        parse_args(&args(&["list", "--verbose"])).unwrap(),
        Command::List { verbose: true }
    );
    assert_eq!(
        parse_args(&args(&["verify", "image.img"])).unwrap(),
        Command::Verify {
            image: PathBuf::from("image.img"),
            verbose: false
        }
    );
    assert_eq!(
        parse_args(&args(&["inspect", "image.img", "--verbose"])).unwrap(),
        Command::Inspect {
            image: PathBuf::from("image.img"),
            verbose: true
        }
    );
    assert_eq!(
        parse_args(&args(&[
            "preview",
            "image.img",
            "--overlay",
            "a",
            "--overlay",
            "b"
        ]))
        .unwrap(),
        Command::Preview {
            image: PathBuf::from("image.img"),
            overlays: vec![PathBuf::from("a"), PathBuf::from("b")],
            deletions: Vec::new(),
            verbose: false
        }
    );
    assert_eq!(
        parse_args(&args(&[
            "compose",
            "image.img",
            "--overlay",
            "a",
            "--output",
            "out.img"
        ]))
        .unwrap(),
        Command::Compose {
            image: PathBuf::from("image.img"),
            overlays: vec![PathBuf::from("a")],
            deletions: Vec::new(),
            output: PathBuf::from("out.img"),
            verbose: false
        }
    );
    assert_eq!(
        parse_args(&args(&[
            "preview",
            "image.img",
            "--delete",
            "/etc/old.conf",
            "--delete=/etc/other.conf"
        ]))
        .unwrap(),
        Command::Preview {
            image: PathBuf::from("image.img"),
            overlays: Vec::new(),
            deletions: vec!["/etc/old.conf".into(), "/etc/other.conf".into()],
            verbose: false
        }
    );
    assert_eq!(
        parse_args(&args(&[
            "compose",
            "image.img",
            "--delete",
            "/etc/old.conf",
            "--output",
            "out.img"
        ]))
        .unwrap(),
        Command::Compose {
            image: PathBuf::from("image.img"),
            overlays: Vec::new(),
            deletions: vec!["/etc/old.conf".into()],
            output: PathBuf::from("out.img"),
            verbose: false
        }
    );
    assert_eq!(parse_args(&args(&["--help"])).unwrap(), Command::Help);
    assert_eq!(parse_args(&args(&["--version"])).unwrap(), Command::Version);
}

#[test]
fn invalid_invocations_return_usage_exit_code() {
    for bad in [
        vec!["preview", "image.img"],
        vec!["preview", "image.img", "--overlay"],
        vec!["compose", "image.img", "--overlay", "a"],
        vec!["compose", "image.img", "--output", "out.img"],
        vec![
            "compose",
            "image.img",
            "--overlay",
            "a",
            "--output",
            "a",
            "--output",
            "b",
        ],
        vec!["verify"],
        vec!["verify", "a", "b"],
        vec!["list", "extra"],
        vec!["--unknown"],
        vec!["--ascii", "--unicode"],
        vec!["image.img", "--bogus"],
        vec!["--device", "/dev/sdc"],
        vec!["image.img", "--flash", "/dev/sdc"],
        vec!["--force"],
        vec!["--yes"],
        vec!["--probe-card", "fixture"],
        vec!["--card-activate", "fixture"],
        vec!["--card-session", "fixture"],
        vec!["--destination", "/dev/sdc"],
    ] {
        let error = parse_args(&args(&bad)).unwrap_err();
        assert_eq!(error.code, EXIT_USAGE, "{bad:?}: {}", error.message);
        assert!(!error.message.is_empty());
    }
    assert!(USAGE.contains("raven-flash preview IMAGE"));
    assert!(USAGE.contains("--delete GUEST_PATH"));
    assert!(USAGE.contains("Physical flashing is available only through the interactive TUI"));
    assert!(USAGE.contains("no typed device path"));
}

#[test]
fn verbose_and_ascii_flags_do_not_change_command_semantics() {
    let parsed = parse_args(&args(&["--ascii", "--verbose", "inspect", "image.img"])).unwrap();
    assert_eq!(
        parsed,
        Command::Inspect {
            image: PathBuf::from("image.img"),
            verbose: true
        }
    );
    let parsed = parse_args(&args(&["--unicode", "image.img"])).unwrap();
    assert!(matches!(parsed, Command::Tui { ascii: false, .. }));
}

#[test]
fn verify_detects_tampered_checksum_and_accepts_missing_sidecars() {
    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    // No sidecars: verify still proves structural + fsck integrity with a note.
    let result = command_verify(&fixture.image, false);
    assert!(result.is_ok(), "{result:?}");
    write_official_sidecars(&fixture);
    command_verify(&fixture.image, true).unwrap();
    let name = fixture.image.file_name().unwrap().to_str().unwrap();
    let checksum_path = fixture.image.with_file_name(format!("{name}.sha256"));
    fs::write(&checksum_path, format!("{}  {name}\n", "0".repeat(64))).unwrap();
    let error = command_verify(&fixture.image, false).unwrap_err();
    assert_eq!(error.code, EXIT_VERIFY);
    assert!(error.message.contains("verification failed"));
}

#[test]
fn inspect_reports_empty_command_success_and_invalid_image_failure() {
    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    command_inspect(&fixture.image, false).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let bogus = dir.path().join("bogus.img");
    fs::write(&bogus, b"not an image").unwrap();
    let error = command_inspect(&bogus, false).unwrap_err();
    assert_eq!(error.code, EXIT_VERIFY);
}

#[test]
fn preview_and_compose_exit_codes_for_conflict_and_space() {
    let fixture = build_image(8 * 1024 * 1024, 183, |_| {});
    write_official_sidecars(&fixture);
    let overlay = tempfile::tempdir().unwrap();
    let good = overlay.path().join("good");
    write_overlay_file(&good, "etc/good.conf", b"ok\n", 0o644);
    command_preview(&fixture.image, std::slice::from_ref(&good), &[], false).unwrap();

    let conflict = overlay.path().join("conflict");
    write_overlay_file(&conflict, "usr", b"file over dir\n", 0o644);
    let error =
        command_preview(&fixture.image, std::slice::from_ref(&conflict), &[], false).unwrap_err();
    assert_eq!(error.code, EXIT_OVERLAY);
    let error = command_compose(
        &fixture.image,
        &[conflict],
        &[],
        &overlay.path().join("conflict.img"),
        false,
    )
    .unwrap_err();
    assert_eq!(error.code, EXIT_OVERLAY);
    assert!(!overlay.path().join("conflict.img").exists());

    let huge = overlay.path().join("huge");
    write_overlay_file(&huge, "opt/huge.bin", &vec![1u8; 16 * 1024 * 1024], 0o644);
    let error =
        command_preview(&fixture.image, std::slice::from_ref(&huge), &[], false).unwrap_err();
    assert_eq!(error.code, EXIT_SPACE);
    assert!(error.message.contains("insufficient UFS space"));
    let out = overlay.path().join("huge.img");
    let error = command_compose(&fixture.image, &[huge], &[], &out, false).unwrap_err();
    assert_eq!(error.code, EXIT_SPACE);
    assert!(!out.exists());

    let out = overlay.path().join("custom.img");
    command_compose(&fixture.image, &[good], &[], &out, true).unwrap();
    let opened = open_image(&out).unwrap();
    assert!(opened.info.verification.developer_modified);
    // Re-publishing over an existing output is refused.
    let error = command_compose(
        &fixture.image,
        &[overlay.path().join("good")],
        &[],
        &out,
        false,
    )
    .unwrap_err();
    assert_eq!(error.code, EXIT_ERROR);
    assert!(error.message.contains("composition failed"));
}

#[test]
fn preview_lines_distinguish_all_change_classes() {
    let fixture = build_image(8 * 1024 * 1024, 183, |host| {
        write_overlay_file(host, "etc/existing.conf", b"old\n", 0o644);
    });
    let base = open_image(&fixture.image).unwrap();
    let overlay = tempfile::tempdir().unwrap();
    let root = overlay.path().join("o");
    write_overlay_file(&root, "etc/existing.conf", b"new\n", 0o644);
    write_overlay_file(&root, "etc/added.conf", b"new\n", 0o644);
    write_overlay_file(
        &root,
        "usr/bin/sh",
        &fs::read(fixture.host_tree.join("usr/bin/sh")).unwrap(),
        0o755,
    );
    let plan = plan_image_with_deletions(&base, &[root], &[]).unwrap();
    let lines = preview_lines(&plan, true).join("\n");
    assert!(lines.contains("~ /etc/existing.conf"));
    assert!(lines.contains("+ /etc/added.conf"));
    assert!(lines.contains("= /usr/bin/sh"));
    assert!(lines.contains("Totals:"));
    assert!(lines.contains("Target ELF architecture: aarch64"));
    assert!(
        preview_lines(&plan, false)
            .iter()
            .any(|line| line.contains("Added"))
    );
}

#[test]
fn deletion_only_preview_and_compose_record_provenance() {
    let fixture = build_image(8 * 1024 * 1024, 183, |host| {
        write_overlay_file(host, "etc/obsolete.conf", b"old\n", 0o644);
    });
    let base_sha = write_official_sidecars(&fixture);
    let deletions = vec!["/etc/obsolete.conf".to_string()];
    let lines = preview_lines(
        &plan_image_with_deletions(&open_image(&fixture.image).unwrap(), &[], &deletions).unwrap(),
        false,
    )
    .join("\n");
    assert!(lines.contains("- /etc/obsolete.conf"));
    assert!(lines.contains("1 deleted"));

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("deleted.img");
    command_compose(&fixture.image, &[], &deletions, &out, false).unwrap();
    let opened = open_image(&out).unwrap();
    assert!(opened.info.verification.developer_modified);
    assert!(opened.info.verification.deployable());
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(out.with_extension("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["composition"]["schema"], 1);
    assert_eq!(manifest["composition"]["counts"]["deleted"], 1);
    assert_eq!(manifest["composition"]["source_sha256"], base_sha);
    let fs_root = raven_image::BaseFs::open(
        &out,
        opened.info.root.start_byte,
        opened.info.root.size_bytes,
    )
    .unwrap();
    let mut fs_root = fs_root;
    assert!(matches!(
        fs_root.lstat("/etc/obsolete.conf").unwrap(),
        raven_image::BaseEntry::Missing
    ));
    assert_eq!(base_sha.len(), 64);
    assert!(fixture.image.exists());
}
