// SPDX-License-Identifier: BSD-3-Clause
use super::*;

#[test]
fn overlay_cannot_reintroduce_legacy_root_directories() {
    for name in ["bin", "sbin", "lib", "lib64", "libexec"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(name)).unwrap();
        assert!(scan_overlay(dir.path(), 0).is_err());
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("usr/bin")).unwrap();
    assert!(scan_overlay(dir.path(), 0).is_ok());
}

#[test]
fn symlink_escape_detection_stays_inside_target() {
    assert!(validate_symlink_target("/usr/lib/libfoo.so", "/usr/bin/tool").is_ok());
    assert!(validate_symlink_target("../lib/libfoo.so", "/usr/bin/tool").is_ok());
    assert!(validate_symlink_target("../../etc/passwd", "/usr/bin/tool").is_ok());
    assert!(validate_symlink_target("../../../etc/passwd", "/usr/bin/tool").is_err());
    assert!(validate_symlink_target("/../etc/passwd", "/usr/bin/tool").is_err());
    assert!(validate_symlink_target("", "/usr/bin/tool").is_err());
}

#[test]
fn change_markers_and_blocking_are_explicit() {
    assert_eq!(ChangeKind::Added.marker(), '+');
    assert_eq!(ChangeKind::Replaced.marker(), '~');
    assert_eq!(ChangeKind::Unchanged.marker(), '=');
    assert_eq!(ChangeKind::Conflicting.marker(), '!');
    assert_eq!(ChangeKind::Invalid.marker(), 'x');
    assert!(ChangeKind::Conflicting.blocks());
    assert!(ChangeKind::Invalid.blocks());
    assert!(!ChangeKind::Added.blocks());
}

#[test]
fn space_rounding_and_shortage_reporting() {
    assert_eq!(round_up(0, 512), 0);
    assert_eq!(round_up(1, 512), 512);
    assert_eq!(round_up(512, 512), 512);
    assert_eq!(round_up(513, 512), 1024);
    let space = SpaceEstimate {
        required_bytes: 2048,
        available_bytes: 1024,
        capacity_bytes: 4096,
        required_inodes: 5,
        free_inodes: 3,
        sufficient: false,
    };
    assert_eq!(space.shortage_bytes(), 1024);
    assert_eq!(space.shortage_inodes(), 2);
}

#[test]
fn parent_candidates_walk_to_root() {
    assert_eq!(
        parent_candidates("/usr/bin/raven-demo"),
        ["/usr/bin", "/usr"]
    );
    assert!(parent_candidates("/top").is_empty());
}

#[test]
fn overlay_manifest_metadata_is_not_a_guest_entry() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(crate::manifest::OVERLAY_MANIFEST_FILENAME),
        "version = 1\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("etc")).unwrap();
    std::fs::write(dir.path().join("etc/hello.conf"), b"hello\n").unwrap();
    let scanned = scan_overlay(dir.path(), 0).unwrap();
    assert!(
        scanned
            .iter()
            .all(|entry| entry.path != "/.raven-overlay.toml"),
        "metadata file leaked into overlay scan"
    );
    assert!(scanned.iter().any(|entry| entry.path == "/etc/hello.conf"));
}
