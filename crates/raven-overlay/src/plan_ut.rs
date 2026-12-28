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
    assert_eq!(ChangeKind::Deleted.marker(), '-');
    assert_eq!(ChangeKind::Deleted.label(), "Deleted");
    assert_eq!(ChangeKind::Unchanged.marker(), '=');
    assert_eq!(ChangeKind::Conflicting.marker(), '!');
    assert_eq!(ChangeKind::Invalid.marker(), 'x');
    assert!(ChangeKind::Conflicting.blocks());
    assert!(ChangeKind::Invalid.blocks());
    assert!(!ChangeKind::Added.blocks());
    assert!(!ChangeKind::Deleted.blocks());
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

use raven_image::{
    FatInfo, FileSlice, GptSummary, ImageInfo, PartitionRole, PartitionSummary, SidecarState,
    Sidecars, VerificationReport,
};
use std::os::unix::fs::{PermissionsExt, symlink};
use ufs_core::BlockIo;

struct Fixture {
    _dir: tempfile::TempDir,
    image: OpenedImage,
}

fn write_host_file(root: &Path, relative: &str, bytes: &[u8], mode: u32) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, bytes).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn format_root(dir: &Path, root_bytes: u64, populate: impl FnOnce(&Path)) -> PathBuf {
    let host = dir.join("host");
    std::fs::create_dir_all(host.join("etc")).unwrap();
    std::fs::create_dir_all(host.join("usr")).unwrap();
    std::fs::create_dir_all(host.join("var")).unwrap();
    populate(&host);
    let root_path = dir.join("root.ufs");
    ufs_mkfs::format_image(
        &root_path,
        &ufs_mkfs::MkfsOptions {
            size: root_bytes,
            version: 2,
            block_size: 4096,
            fragment_size: 512,
            bytes_per_inode: 4096,
            minfree: 5,
            label: "",
            timestamp: 0,
        },
        Some(&host),
    )
    .unwrap();
    root_path
}

fn opened_raw(root_path: PathBuf, root_bytes: u64) -> OpenedImage {
    let fs = BaseFs::open(&root_path, 0, root_bytes).unwrap();
    let statfs = fs.statfs();
    let fragment = u64::from(statfs.fragment_size);
    let root_fs = RootFsInfo {
        capacity_bytes: statfs.blocks.saturating_mul(fragment),
        available_bytes: statfs.blocks_free.saturating_mul(fragment),
        fragment_size: statfs.fragment_size,
        block_size: statfs.block_size,
        free_inodes: statfs.files_free,
        total_inodes: statfs.files,
    };
    let root_part = PartitionSummary {
        index: 2,
        name: "root".into(),
        start_lba: 0,
        sectors: root_bytes / 512,
        start_byte: 0,
        size_bytes: root_bytes,
        role: PartitionRole::Root,
        filesystem: "UFS".into(),
        type_guid: String::new(),
    };
    let boot_part = PartitionSummary {
        index: 1,
        name: "boot".into(),
        start_lba: 0,
        sectors: 1,
        start_byte: 0,
        size_bytes: 512,
        role: PartitionRole::Boot,
        filesystem: "FAT32".into(),
        type_guid: String::new(),
    };
    let info = ImageInfo {
        path: root_path,
        size: root_bytes,
        sha256: String::new(),
        gpt: GptSummary {
            disk_guid: String::new(),
            canonical_backup: true,
            partitions: vec![boot_part.clone(), root_part.clone()],
        },
        boot: boot_part,
        root: root_part,
        fat: FatInfo {
            kind: "FAT32".into(),
            label: None,
            bytes_per_sector: 512,
            sectors_per_cluster: 1,
            total_sectors: 1,
        },
        ufs_version: "UFS2".into(),
        root_fs,
        os_name: "RavenBSD".into(),
        os_version: None,
        profile: None,
        platform: None,
        architecture: None,
        kernel_revision: None,
        revision: None,
        version: None,
        verification: VerificationReport {
            structural: true,
            checksum: SidecarState::Missing,
            manifest: SidecarState::Missing,
            official_metadata: false,
            developer_modified: false,
            provenance: String::new(),
            sidecars: Sidecars {
                checksum: PathBuf::new(),
                manifest: PathBuf::new(),
            },
        },
        warnings: Vec::new(),
    };
    OpenedImage {
        info,
        parts: Vec::new(),
    }
}

fn build_fixture(root_bytes: u64, populate: impl FnOnce(&Path)) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root_path = format_root(dir.path(), root_bytes, populate);
    let image = opened_raw(root_path, root_bytes);
    Fixture { _dir: dir, image }
}

fn base_fixture() -> Fixture {
    build_fixture(2 * 1024 * 1024, |host| {
        write_host_file(host, "etc/old.conf", b"old\n", 0o644);
        write_host_file(host, "etc/keep.conf", b"keep\n", 0o644);
        write_host_file(host, "etc/replace.conf", b"base\n", 0o644);
        write_host_file(host, "etc/order.conf", b"base\n", 0o644);
        write_host_file(host, "var/tree/sub/child", b"child\n", 0o644);
        std::fs::create_dir_all(host.join("var/tree/empty")).unwrap();
        std::fs::create_dir_all(host.join("var/tree/sub/empty")).unwrap();
        symlink("/etc/keep.conf", host.join("etc/link")).unwrap();
    })
}

fn overlay_with(name: &str, files: &[(&str, &[u8], u32)], manifest: Option<&str>) -> PathBuf {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(name);
    std::fs::create_dir_all(&root).unwrap();
    for (relative, bytes, mode) in files {
        write_host_file(&root, relative, bytes, *mode);
    }
    if let Some(manifest) = manifest {
        std::fs::write(root.join(OVERLAY_MANIFEST_FILENAME), manifest).unwrap();
    }
    // Keep the temporary directory alive for the caller by leaking its path inside
    // a process-scoped temp directory name.
    let kept = std::env::temp_dir().join(format!(
        "raven-overlay-test-{}-{}",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_dir_all(&kept);
    std::fs::rename(&root, &kept).unwrap();
    drop(dir);
    kept
}

fn cleanup_overlay(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
}

fn mutation_summary(plan: &Plan) -> Vec<String> {
    plan.mutations
        .iter()
        .map(|mutation| match mutation {
            Mutation::Mkdir { target, .. } => format!("mkdir {target}"),
            Mutation::PutFile {
                target,
                host,
                expected_size,
                ..
            } => format!(
                "put {target} {} {expected_size}",
                host.file_name().unwrap().to_string_lossy()
            ),
            Mutation::Symlink { target, link, .. } => format!("symlink {target} -> {link}"),
            Mutation::Unlink { target, expected } => {
                format!("unlink {target} {}", crate::kind_name(*expected))
            }
            Mutation::Rmdir { target, .. } => format!("rmdir {target}"),
        })
        .collect()
}

fn change<'a>(plan: &'a Plan, path: &str) -> &'a Change {
    plan.changes
        .iter()
        .find(|change| change.path == path)
        .unwrap_or_else(|| panic!("missing change for {path}"))
}

fn elf_bytes(needed: &[&str]) -> Vec<u8> {
    let mut bytes = vec![0u8; 4096];
    bytes[..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2;
    bytes[5] = 1;
    bytes[6] = 1;
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
    bytes[18..20].copy_from_slice(&183u16.to_le_bytes());
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
    if needed.is_empty() {
        return bytes;
    }
    let strtab_offset = 0x800usize;
    let dynamic_offset = 0x300usize;
    let mut strtab = vec![0u8];
    let mut offsets = Vec::new();
    for name in needed {
        offsets.push(strtab.len() as u64);
        strtab.extend_from_slice(name.as_bytes());
        strtab.push(0);
    }
    bytes[strtab_offset..strtab_offset + strtab.len()].copy_from_slice(&strtab);
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
    bytes[56..58].copy_from_slice(&2u16.to_le_bytes());
    let load = 64usize;
    bytes[load..load + 4].copy_from_slice(&1u32.to_le_bytes());
    bytes[load + 8..load + 16].copy_from_slice(&(strtab_offset as u64).to_le_bytes());
    bytes[load + 16..load + 24].copy_from_slice(&(strtab_offset as u64).to_le_bytes());
    bytes[load + 32..load + 40].copy_from_slice(&0x800u64.to_le_bytes());
    let dynamic_ph = load + 56;
    let dynamic_bytes = (needed.len() as u64 + 4) * 16;
    bytes[dynamic_ph..dynamic_ph + 4].copy_from_slice(&2u32.to_le_bytes());
    bytes[dynamic_ph + 8..dynamic_ph + 16].copy_from_slice(&(dynamic_offset as u64).to_le_bytes());
    bytes[dynamic_ph + 32..dynamic_ph + 40].copy_from_slice(&dynamic_bytes.to_le_bytes());
    let mut entries: Vec<(i64, u64)> = offsets.iter().map(|offset| (1i64, *offset)).collect();
    entries.push((5, strtab_offset as u64));
    entries.push((10, strtab.len() as u64));
    entries.push((0, 0));
    for (index, (tag, value)) in entries.iter().enumerate() {
        let offset = dynamic_offset + index * 16;
        bytes[offset..offset + 8].copy_from_slice(&tag.to_le_bytes());
        bytes[offset + 8..offset + 16].copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn add_hard_link(
    root_path: &Path,
    root_size: u64,
    parent_path: &str,
    name: &str,
    target_name: &str,
) {
    let disk = FileSlice::open(root_path, 0, root_size, true).unwrap();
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

#[test]
fn ordered_remove_readd_and_add_remove_mutations() {
    let base = base_fixture();
    let readd = overlay_with(
        "readd",
        &[("etc/old.conf", b"new\n", 0o644)],
        Some("version = 1\n[remove]\nfiles = [\"/etc/old.conf\"]\n"),
    );
    let plan = plan_image(&base.image, std::slice::from_ref(&readd)).unwrap();
    assert_eq!(
        mutation_summary(&plan),
        ["unlink /etc/old.conf file", "put /etc/old.conf old.conf 4"]
    );
    let change = change(&plan, "/etc/old.conf");
    assert_eq!(change.kind, ChangeKind::Replaced);
    assert_eq!(change.before.as_ref().unwrap().size, 4);
    cleanup_overlay(&readd);

    // Adding an overlay-only file and cancelling it interactively emits no guest mutation.
    let add = overlay_with("add", &[("etc/new.conf", b"new\n", 0o644)], None);
    let plan = plan_image_with_deletions(
        &base.image,
        std::slice::from_ref(&add),
        &["/etc/new.conf".to_string()],
    )
    .unwrap();
    assert!(plan.mutations.is_empty(), "{:?}", plan.mutations);
    assert!(
        plan.changes
            .iter()
            .all(|change| change.path != "/etc/new.conf")
    );
    assert!(!plan.has_blocking_issues());
    cleanup_overlay(&add);

    // A later layer manifest removal cancels the pending addition as well.
    let add = overlay_with("add2", &[("etc/new2.conf", b"new\n", 0o644)], None);
    let remove = overlay_with(
        "remove2",
        &[],
        Some("version = 1\n[remove]\nfiles = [\"/etc/new2.conf\"]\n"),
    );
    let plan = plan_image(&base.image, &[add.clone(), remove.clone()]).unwrap();
    assert!(plan.mutations.is_empty(), "{:?}", plan.mutations);
    assert!(
        plan.changes
            .iter()
            .all(|change| change.path != "/etc/new2.conf")
    );
    cleanup_overlay(&add);
    cleanup_overlay(&remove);
}

#[test]
fn replacement_delete_keeps_ordered_operations_and_before_attributes() {
    let base = base_fixture();
    let overlay = overlay_with(
        "replace-delete",
        &[("etc/replace.conf", b"replacement\n", 0o640)],
        None,
    );
    let plan = plan_image_with_deletions(
        &base.image,
        std::slice::from_ref(&overlay),
        &["/etc/replace.conf".to_string()],
    )
    .unwrap();
    assert_eq!(
        mutation_summary(&plan),
        [
            "put /etc/replace.conf replace.conf 12",
            "unlink /etc/replace.conf file"
        ]
    );
    let change = change(&plan, "/etc/replace.conf");
    assert_eq!(change.kind, ChangeKind::Deleted);
    assert_eq!(change.kind.marker(), '-');
    assert_eq!(change.kind.label(), "Deleted");
    assert!(!change.kind.blocks());
    assert_eq!(
        change.reason.as_deref(),
        Some("deleted by interactive intent")
    );
    let before = change.before.as_ref().unwrap();
    assert_eq!(before.kind, EntryKind::File);
    assert_eq!(before.mode, 0o644);
    assert_eq!(before.size, 5);
    assert_eq!(change.size, 5);
    cleanup_overlay(&overlay);
}

#[test]
fn nested_directory_deletions_are_deduplicated_and_bottom_up() {
    let base = base_fixture();
    let overlay = overlay_with(
        "nested",
        &[],
        Some(
            "version = 1\n[remove]\ndirectories = [\"/var/tree\", \"/var/tree/sub\", \"/var/tree/sub\"]\n",
        ),
    );
    // Duplicate declarations are rejected by the parser; use a separate valid nested manifest.
    assert!(plan_image(&base.image, std::slice::from_ref(&overlay)).is_err());
    cleanup_overlay(&overlay);
    let overlay = overlay_with(
        "nested-ok",
        &[],
        Some("version = 1\n[remove]\ndirectories = [\"/var/tree\", \"/var/tree/sub\"]\n"),
    );
    let plan = plan_image(&base.image, std::slice::from_ref(&overlay)).unwrap();
    assert_eq!(
        mutation_summary(&plan),
        [
            "rmdir /var/tree/empty",
            "unlink /var/tree/sub/child file",
            "rmdir /var/tree/sub/empty",
            "rmdir /var/tree/sub",
            "rmdir /var/tree"
        ]
    );
    let deleted: Vec<&str> = plan
        .changes
        .iter()
        .filter(|change| change.kind == ChangeKind::Deleted)
        .map(|change| change.path.as_str())
        .collect();
    assert_eq!(
        deleted,
        [
            "/var/tree",
            "/var/tree/empty",
            "/var/tree/sub",
            "/var/tree/sub/child",
            "/var/tree/sub/empty"
        ]
    );
    for path in &deleted {
        let change = change(&plan, path);
        assert!(change.before.is_some(), "{path}: missing before attributes");
    }
    cleanup_overlay(&overlay);

    // The same nested set supplied as interactive intents yields the same mutations.
    let plan = plan_image_with_deletions(
        &base.image,
        &[],
        &["/var/tree".to_string(), "/var/tree/sub".to_string()],
    )
    .unwrap();
    assert_eq!(
        mutation_summary(&plan),
        [
            "rmdir /var/tree/empty",
            "unlink /var/tree/sub/child file",
            "rmdir /var/tree/sub/empty",
            "rmdir /var/tree/sub",
            "rmdir /var/tree"
        ]
    );
}

#[test]
fn two_overlays_reversed_produce_deterministic_ordered_mutations() {
    let base = base_fixture();
    let first = overlay_with(
        "first-order",
        &[("etc/order.conf", b"first\n", 0o644)],
        None,
    );
    let second = overlay_with(
        "second-order",
        &[("etc/order.conf", b"second\n", 0o644)],
        None,
    );
    let forward = plan_image(&base.image, &[first.clone(), second.clone()]).unwrap();
    assert_eq!(
        mutation_summary(&forward),
        [
            "put /etc/order.conf order.conf 6",
            "put /etc/order.conf order.conf 7"
        ]
    );
    assert_eq!(forward.mutations.len(), 2);
    let forward_change = change(&forward, "/etc/order.conf");
    assert_eq!(forward_change.kind, ChangeKind::Replaced);
    assert_eq!(forward_change.overlay_index, Some(2));
    assert_eq!(
        forward_change.overlay_root.as_deref(),
        Some(second.as_path())
    );
    let reversed = plan_image(&base.image, &[second.clone(), first.clone()]).unwrap();
    assert_eq!(reversed.mutations.len(), 2);
    assert_eq!(change(&reversed, "/etc/order.conf").overlay_index, Some(2));
    assert_eq!(
        change(&reversed, "/etc/order.conf").overlay_root.as_deref(),
        Some(first.as_path())
    );
    let host_order = |plan: &Plan| -> Vec<String> {
        plan.mutations
            .iter()
            .map(|mutation| match mutation {
                Mutation::PutFile { host, .. } => host
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                other => panic!("unexpected mutation {other:?}"),
            })
            .collect()
    };
    let forward_hosts = host_order(&forward);
    assert!(
        forward_hosts[0].ends_with("first-order"),
        "{forward_hosts:?}"
    );
    assert!(
        forward_hosts[1].ends_with("second-order"),
        "{forward_hosts:?}"
    );
    let reversed_hosts = host_order(&reversed);
    assert!(
        reversed_hosts[0].ends_with("second-order"),
        "{reversed_hosts:?}"
    );
    assert!(
        reversed_hosts[1].ends_with("first-order"),
        "{reversed_hosts:?}"
    );
    cleanup_overlay(&first);
    cleanup_overlay(&second);
}

#[test]
fn missing_type_mismatch_link_and_overlay_removal_semantics() {
    let base = base_fixture();
    let missing = overlay_with(
        "missing",
        &[],
        Some("version = 1\n[remove]\nfiles = [\"/etc/missing.conf\"]\n"),
    );
    let plan = plan_image(&base.image, std::slice::from_ref(&missing)).unwrap();
    assert!(plan.mutations.is_empty());
    let noop = change(&plan, "/etc/missing.conf");
    assert_eq!(noop.kind, ChangeKind::Unchanged);
    assert_eq!(noop.kind.marker(), '=');
    assert!(noop.reason.as_deref().unwrap().contains("absent"));
    assert!(!plan.has_blocking_issues());
    cleanup_overlay(&missing);

    let mismatch = overlay_with(
        "mismatch",
        &[],
        Some("version = 1\n[remove]\nfiles = [\"/var/tree\"]\n"),
    );
    let plan = plan_image(&base.image, std::slice::from_ref(&mismatch)).unwrap();
    assert!(plan.mutations.is_empty());
    let conflict = change(&plan, "/var/tree");
    assert_eq!(conflict.kind, ChangeKind::Conflicting);
    assert!(conflict.reason.as_deref().unwrap().contains("directory"));
    assert!(plan.has_blocking_issues());
    cleanup_overlay(&mismatch);

    let dir_mismatch = overlay_with(
        "dir-mismatch",
        &[],
        Some("version = 1\n[remove]\ndirectories = [\"/etc/keep.conf\"]\n"),
    );
    let plan = plan_image(&base.image, std::slice::from_ref(&dir_mismatch)).unwrap();
    assert!(plan.mutations.is_empty());
    assert_eq!(
        change(&plan, "/etc/keep.conf").kind,
        ChangeKind::Conflicting
    );
    cleanup_overlay(&dir_mismatch);

    let link = overlay_with(
        "link-delete",
        &[],
        Some("version = 1\n[remove]\nfiles = [\"/etc/link\"]\n"),
    );
    let plan = plan_image(&base.image, std::slice::from_ref(&link)).unwrap();
    assert_eq!(mutation_summary(&plan), ["unlink /etc/link symlink"]);
    let deleted = change(&plan, "/etc/link");
    assert_eq!(deleted.kind, ChangeKind::Deleted);
    assert_eq!(deleted.before.as_ref().unwrap().kind, EntryKind::Symlink);
    assert!(
        plan.changes
            .iter()
            .all(|change| change.path != "/etc/keep.conf")
    );
    cleanup_overlay(&link);

    // Removing an overlay from the ordered list removes its deletion intent.
    let add = overlay_with("keep-add", &[("etc/extra.conf", b"extra\n", 0o644)], None);
    let remover = overlay_with(
        "remover",
        &[],
        Some("version = 1\n[remove]\nfiles = [\"/etc/old.conf\"]\n"),
    );
    let with_remover = plan_image(&base.image, &[add.clone(), remover.clone()]).unwrap();
    assert!(with_remover.deleted_count() == 1);
    assert!(change(&with_remover, "/etc/old.conf").kind == ChangeKind::Deleted);
    let without_remover = plan_image(&base.image, std::slice::from_ref(&add)).unwrap();
    assert_eq!(without_remover.deleted_count(), 0);
    assert!(
        without_remover
            .mutations
            .iter()
            .all(|mutation| target_of_mutation(mutation) != "/etc/old.conf")
    );
    cleanup_overlay(&add);
    cleanup_overlay(&remover);
}

#[test]
fn deletion_only_plans_need_no_payload_and_peak_accounting_keeps_failures() {
    let base = base_fixture();
    let plan = plan_image_with_deletions(&base.image, &[], &["/etc/old.conf".to_string()]).unwrap();
    assert_eq!(mutation_summary(&plan), ["unlink /etc/old.conf file"]);
    assert_eq!(plan.space.required_bytes, 0);
    assert_eq!(plan.space.required_inodes, 0);
    assert_eq!(plan.incoming_bytes(), 0);
    assert!(plan.space.sufficient);
    assert!(!plan.has_blocking_issues());
    assert_eq!(plan.totals().deleted, 1);

    let huge = vec![0x5a; 8 * 1024 * 1024];
    let replace = overlay_with("huge-delete", &[("etc/replace.conf", &huge, 0o644)], None);
    let plan = plan_image_with_deletions(
        &base.image,
        std::slice::from_ref(&replace),
        &["/etc/replace.conf".to_string()],
    )
    .unwrap();
    assert_eq!(plan.mutations.len(), 2);
    assert!(!plan.space.sufficient);
    assert!(plan.space.shortage_bytes() > 0);
    assert!(plan.has_blocking_issues());
    assert!(plan.space.explanation().contains("insufficient"));
    cleanup_overlay(&replace);
}

#[test]
fn hard_links_do_not_release_blocks_and_byte_inode_shortages_are_reported() {
    let root_bytes = 2 * 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let root_path = format_root(dir.path(), root_bytes, |host| {
        write_host_file(host, "etc/shared", &vec![0x31; 64 * 1024], 0o644);
    });
    add_hard_link(&root_path, root_bytes, "/etc", "shared-link", "shared");
    let image = opened_raw(root_path, root_bytes);
    let available = image.info.root_fs.available_bytes;
    let new_size = (available + 512) as usize;
    let remove = overlay_with(
        "hardlink",
        &[("etc/new.bin", &vec![0x42; new_size], 0o644)],
        Some("version = 1\n[remove]\nfiles = [\"/etc/shared-link\"]\n"),
    );
    let plan = plan_image(&image, std::slice::from_ref(&remove)).unwrap();
    assert_eq!(plan.mutations.len(), 2);
    assert!(plan.space.required_bytes > plan.space.available_bytes);
    assert!(!plan.space.sufficient);
    assert!(plan.space.required_inodes >= 1);
    cleanup_overlay(&remove);

    let base = base_fixture();
    let add = overlay_with("shortages", &[("etc/small.conf", b"x\n", 0o644)], None);
    let mut no_inodes = base.image.clone();
    no_inodes.info.root_fs.free_inodes = 0;
    let plan = plan_image(&no_inodes, std::slice::from_ref(&add)).unwrap();
    assert!(!plan.space.sufficient);
    assert!(plan.space.shortage_inodes() > 0);
    assert_eq!(plan.space.shortage_bytes(), 0);
    assert!(plan.space.explanation().contains("inode"));
    let mut no_bytes = base.image.clone();
    no_bytes.info.root_fs.available_bytes = 0;
    no_bytes.info.root_fs.free_inodes = 10_000;
    let plan = plan_image(&no_bytes, std::slice::from_ref(&add)).unwrap();
    assert!(!plan.space.sufficient);
    assert!(plan.space.shortage_bytes() > 0);
    assert_eq!(plan.space.shortage_inodes(), 0);
    assert!(plan.space.explanation().contains("byte"));
    cleanup_overlay(&add);
}

#[test]
fn dependencies_use_final_effective_lookup_and_deleting_restoring_library_changes_warnings() {
    let base = base_fixture();
    let app = overlay_with(
        "dep-app",
        &[("usr/bin/app", &elf_bytes(&["libfoo.so.1"]), 0o755)],
        None,
    );
    let lib = overlay_with(
        "dep-lib",
        &[("usr/lib/libfoo.so.1", b"library\n", 0o644)],
        None,
    );
    let missing = plan_image(&base.image, std::slice::from_ref(&app)).unwrap();
    assert!(
        missing
            .missing_libraries
            .iter()
            .any(|warning| warning.contains("libfoo.so.1")),
        "{:?}",
        missing.missing_libraries
    );
    assert!(!missing.has_blocking_issues());

    let both = plan_image(&base.image, &[app.clone(), lib.clone()]).unwrap();
    assert!(
        both.missing_libraries.is_empty(),
        "{:?}",
        both.missing_libraries
    );
    let deleted = plan_image_with_deletions(
        &base.image,
        &[app.clone(), lib.clone()],
        &["/usr/lib/libfoo.so.1".to_string()],
    )
    .unwrap();
    assert!(
        deleted
            .missing_libraries
            .iter()
            .any(|warning| warning.contains("libfoo.so.1")),
        "{:?}",
        deleted.missing_libraries
    );
    let totals = deleted.totals();
    assert_eq!(totals.added, deleted.added_count());
    assert_eq!(totals.deleted, deleted.deleted_count());
    assert_eq!(totals.conflicting, deleted.conflict_count());
    assert_eq!(totals.invalid, deleted.invalid_count());
    cleanup_overlay(&app);
    cleanup_overlay(&lib);
}
