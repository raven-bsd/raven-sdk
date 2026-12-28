// SPDX-License-Identifier: BSD-3-Clause
use super::*;
use std::fs;
use std::io::Write;
use ufs_mkfs::MkfsOptions;

fn partition(fs_name: Option<&str>, size: u64) -> PartitionSnapshot {
    let mut part = PartitionSnapshot::new("/dev/sdc1", Some(1), 0, size / 512, 512).unwrap();
    part.filesystem = fs_name.map(str::to_owned);
    part.label = Some("TEST".into());
    part
}

fn snapshot_for(fs_name: Option<&str>, size: u64) -> MediaSnapshot {
    let mut snapshot = MediaSnapshot::synthetic(
        "sdc",
        "Fixture",
        "Read-only test",
        size,
        MediaKind::UsbCardReader,
    );
    snapshot.partitions = vec![partition(fs_name, size)];
    snapshot.partition_table = Some("GPT".into());
    snapshot
}

#[test]
fn snapshots_distinguish_sequence_mounts_signatures_and_unknowns() {
    let base = MediaSnapshot::synthetic("sdc", "Vendor", "Model", 16 << 30, MediaKind::SdCard);
    let mut generation = base.clone();
    generation.generation = 99;
    assert_eq!(base, generation);

    let mut seq = base.clone();
    seq.identity.disk_sequence = Some(2);
    assert_ne!(base, seq);

    let mut mounts = base.clone();
    mounts.mount_state = MountState::Mounted {
        points: vec!["/media/user/CARD".into()],
    };
    mounts.mounts.push(MountRecord {
        device_path: "/dev/sdc1".into(),
        mount_point: "/media/user/CARD".into(),
        mount_id: Some(7),
        file_system: Some("vfat".into()),
        read_only: None,
    });
    assert_ne!(base, mounts);

    let mut signatures = base.clone();
    let mut part = partition(Some("vfat"), 1 << 20);
    signatures.partitions.push(part.clone());
    let mut changed = signatures.clone();
    part.filesystem = Some("ufs".into());
    changed.partitions = vec![part];
    assert_ne!(signatures, changed);

    let mut unknown = base.clone();
    unknown.vendor = None;
    unknown.identity.serial = None;
    unknown.capacity_bytes = None;
    assert_ne!(base, unknown);
    assert!(base.model.is_some());
}

#[test]
fn guest_paths_reject_traversal_and_sanitize_controls() {
    assert_eq!(
        normalize_guest_path("/usr//bin/./tool").unwrap(),
        "/usr/bin/tool"
    );
    for bad in [
        "etc/passwd",
        "/etc/../passwd",
        "/etc/\0x",
        "/etc/\n",
        "/etc\\x",
    ] {
        assert!(normalize_guest_path(bad).is_err(), "{bad:?}");
    }
    let clean = sanitize_display("a\u{1}b\nc\u{7f}d", 16);
    assert_eq!(clean, "a?b?c?d");
    assert!(!clean.chars().any(char::is_control));
}

fn fat16_fixture() -> Vec<u8> {
    let total_sectors: u16 = 5000;
    let bytes = vec![0u8; usize::from(total_sectors) * 512];
    let mut fat = bytes;
    fat[0] = 0xeb;
    fat[1] = 0x3c;
    fat[2] = 0x90;
    fat[11..13].copy_from_slice(&512u16.to_le_bytes());
    fat[13] = 1;
    fat[14..16].copy_from_slice(&1u16.to_le_bytes());
    fat[16] = 1;
    fat[17..19].copy_from_slice(&16u16.to_le_bytes());
    fat[19..21].copy_from_slice(&total_sectors.to_le_bytes());
    fat[21] = 0xf8;
    fat[22..24].copy_from_slice(&20u16.to_le_bytes());
    fat[43..54].copy_from_slice(b"TESTVOL    ");
    fat[510..512].copy_from_slice(&[0x55, 0xaa]);
    // FAT entries for clusters 2, 3 and 4 are end-of-chain.
    for cluster in 2usize..=4 {
        fat[512 + cluster * 2..512 + cluster * 2 + 2].copy_from_slice(&0xffffu16.to_le_bytes());
    }
    // Root directory starts at sector 21 (reserved 1 + FAT 20).
    let root = 21 * 512;
    write_fat_entry(&mut fat[root..root + 32], b"HELLO   TXT", 0x20, 2, 12);
    write_fat_entry(&mut fat[root + 32..root + 64], b"SYSTEM     ", 0x10, 3, 0);
    // Cluster 2 is at sector 22, cluster 3 at sector 23, cluster 4 at sector 24.
    fat[22 * 512..22 * 512 + 12].copy_from_slice(b"Hello\nWorld!");
    let sub = 23 * 512;
    write_fat_entry(&mut fat[sub..sub + 32], b"INNER   BIN", 0x20, 4, 4);
    fat[24 * 512..24 * 512 + 4].copy_from_slice(b"data");
    fat
}

fn write_fat_entry(entry: &mut [u8], name: &[u8; 11], attr: u8, cluster: u16, size: u32) {
    entry[..11].copy_from_slice(name);
    entry[11] = attr;
    entry[26..28].copy_from_slice(&cluster.to_le_bytes());
    entry[28..32].copy_from_slice(&size.to_le_bytes());
}

#[test]
fn fat_fixture_lists_previews_and_rejects_unsafe_requests() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fat.img");
    let image = fat16_fixture();
    fs::write(&path, &image).unwrap();
    let snapshot = snapshot_for(Some("vfat"), image.len() as u64);

    let response = preview_fixture(
        &path,
        &snapshot,
        &MediaDetailRequest::ListFiles {
            partition_index: 1,
            path: "/".into(),
            max_entries: Some(16),
        },
    )
    .unwrap();
    let MediaDetailResponse::Files(listing) = response else {
        panic!("expected directory listing");
    };
    let names: Vec<&str> = listing
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, vec!["HELLO.TXT", "SYSTEM"]);
    assert_eq!(listing.entries[0].kind, EntryKind::File);
    assert_eq!(listing.entries[1].kind, EntryKind::Directory);
    assert!(!listing.truncated);

    let nested = preview_fixture(
        &path,
        &snapshot,
        &MediaDetailRequest::ListFiles {
            partition_index: 1,
            path: "/SYSTEM".into(),
            max_entries: None,
        },
    )
    .unwrap();
    let MediaDetailResponse::Files(nested) = nested else {
        panic!("expected nested listing");
    };
    assert_eq!(nested.entries[0].name, "INNER.BIN");

    let preview = preview_fixture(
        &path,
        &snapshot,
        &MediaDetailRequest::PreviewFile {
            partition_index: 1,
            path: "/HELLO.TXT".into(),
            max_bytes: Some(5),
        },
    )
    .unwrap();
    let MediaDetailResponse::File(preview) = preview else {
        panic!("expected file preview");
    };
    assert_eq!(preview.bytes, b"Hello");
    assert_eq!(preview.size_bytes, Some(12));
    assert!(preview.truncated);

    let full = preview_fixture(
        &path,
        &snapshot,
        &MediaDetailRequest::PreviewFile {
            partition_index: 1,
            path: "/hello.txt".into(),
            max_bytes: None,
        },
    )
    .unwrap();
    let MediaDetailResponse::File(full) = full else {
        panic!("expected file preview");
    };
    assert_eq!(full.bytes, b"Hello\nWorld!");
    assert!(!full.text.chars().any(char::is_control));
    assert!(!full.truncated);

    assert!(matches!(
        preview_fixture(
            &path,
            &snapshot,
            &MediaDetailRequest::ListFiles {
                partition_index: 1,
                path: "/../etc".into(),
                max_entries: None,
            },
        ),
        Err(MediaError::InvalidPath(_))
    ));
    assert!(matches!(
        preview_fixture(
            &path,
            &snapshot,
            &MediaDetailRequest::PreviewFile {
                partition_index: 1,
                path: "/SYSTEM".into(),
                max_bytes: None,
            },
        ),
        Err(MediaError::InvalidRequest(_))
    ));
}

#[test]
fn unsupported_malformed_and_out_of_bounds_filesystems_fail_safely() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.img");
    let valid = fat16_fixture();
    fs::write(&path, &valid).unwrap();

    let unsupported_snapshot = snapshot_for(Some("ext4"), valid.len() as u64);
    let response = preview_fixture(
        &path,
        &unsupported_snapshot,
        &MediaDetailRequest::ListFiles {
            partition_index: 1,
            path: "/".into(),
            max_entries: None,
        },
    )
    .unwrap();
    let MediaDetailResponse::Unsupported(unsupported) = response else {
        panic!("expected unsupported response");
    };
    assert!(unsupported.explanation.contains("ext4"));
    assert_eq!(unsupported.partition.size_bytes, valid.len() as u64);
    assert_eq!(unsupported.partition.sector_size_bytes, 512);

    let mut malformed = valid.clone();
    malformed[0] = 0;
    fs::write(&path, &malformed).unwrap();
    let snapshot = snapshot_for(Some("vfat"), malformed.len() as u64);
    assert!(matches!(
        preview_fixture(
            &path,
            &snapshot,
            &MediaDetailRequest::ListFiles {
                partition_index: 1,
                path: "/".into(),
                max_entries: None,
            },
        ),
        Err(MediaError::InvalidData(_))
    ));

    let oversized = snapshot_for(Some("vfat"), valid.len() as u64 + 4096);
    assert!(matches!(
        preview_fixture(
            &path,
            &oversized,
            &MediaDetailRequest::ListFiles {
                partition_index: 1,
                path: "/".into(),
                max_entries: None,
            },
        ),
        Err(MediaError::InvalidData(_))
    ));

    let unknown = snapshot_for(None, valid.len() as u64);
    let response = preview_fixture(
        &path,
        &unknown,
        &MediaDetailRequest::PreviewFile {
            partition_index: 1,
            path: "/HELLO.TXT".into(),
            max_bytes: None,
        },
    )
    .unwrap();
    assert!(matches!(response, MediaDetailResponse::Unsupported(_)));
}

fn ufs_fixture(dir: &Path) -> std::path::PathBuf {
    let host = dir.join("host");
    fs::create_dir_all(host.join("subdir")).unwrap();
    let mut file = fs::File::create(host.join("hello.txt")).unwrap();
    file.write_all(b"hello ufs\n").unwrap();
    fs::write(host.join("subdir/nested.txt"), b"nested").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", host.join("escape")).unwrap();
    let image = dir.join("ufs.img");
    ufs_mkfs::format_image(
        &image,
        &MkfsOptions {
            size: 8 * 1024 * 1024,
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
    image
}

#[test]
fn ufs_fixture_lists_previews_and_rejects_symlink_escape() {
    let dir = tempfile::tempdir().unwrap();
    let image = ufs_fixture(dir.path());
    let size = fs::metadata(&image).unwrap().len();
    let snapshot = snapshot_for(Some("ufs"), size);

    let response = preview_fixture(
        &image,
        &snapshot,
        &MediaDetailRequest::ListFiles {
            partition_index: 1,
            path: "/".into(),
            max_entries: Some(32),
        },
    )
    .unwrap();
    let MediaDetailResponse::Files(listing) = response else {
        panic!("expected UFS listing");
    };
    assert!(
        listing
            .entries
            .iter()
            .any(|entry| entry.name == "hello.txt")
    );
    let escape = listing
        .entries
        .iter()
        .find(|entry| entry.name == "escape")
        .unwrap();
    assert_eq!(escape.kind, EntryKind::Symlink);

    let preview = preview_fixture(
        &image,
        &snapshot,
        &MediaDetailRequest::PreviewFile {
            partition_index: 1,
            path: "/hello.txt".into(),
            max_bytes: Some(64),
        },
    )
    .unwrap();
    let MediaDetailResponse::File(preview) = preview else {
        panic!("expected UFS file preview");
    };
    assert_eq!(preview.bytes, b"hello ufs\n");
    assert!(!preview.text.chars().any(char::is_control));
    assert!(!preview.truncated);

    assert!(matches!(
        preview_fixture(
            &image,
            &snapshot,
            &MediaDetailRequest::PreviewFile {
                partition_index: 1,
                path: "/escape".into(),
                max_bytes: None,
            },
        ),
        Err(MediaError::InvalidPath(_))
    ));
    assert!(matches!(
        preview_fixture(
            &image,
            &snapshot,
            &MediaDetailRequest::ListFiles {
                partition_index: 1,
                path: "/escape".into(),
                max_entries: None,
            },
        ),
        Err(MediaError::InvalidPath(_))
    ));

    let bad = dir.path().join("bad-ufs.img");
    fs::write(&bad, vec![0u8; size as usize]).unwrap();
    assert!(matches!(
        preview_fixture(
            &bad,
            &snapshot,
            &MediaDetailRequest::ListFiles {
                partition_index: 1,
                path: "/".into(),
                max_entries: None,
            },
        ),
        Err(MediaError::InvalidData(_))
    ));
}

#[test]
fn unknown_overview_metadata_stays_unknown() {
    let snapshot = MediaSnapshot::synthetic(
        "sdc",
        "Generic",
        "Reader",
        16 << 30,
        MediaKind::UsbCardReader,
    );
    assert_eq!(snapshot.installation.operating_system, None);
    assert_eq!(snapshot.installation.architecture, None);
    assert_eq!(snapshot.installation.platform, None);
    let overview = MediaOverview::from_snapshot(&snapshot);
    assert_eq!(overview.installation, snapshot.installation);
    assert_eq!(overview.capacity_bytes, Some(16 << 30));
    assert_eq!(overview.media_identity, snapshot.identity);
    assert_eq!(overview.reader, snapshot.reader);
}

#[test]
fn preview_media_snapshot_checks_eligibility_cancel_and_fixture_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fat.img");
    let image = fat16_fixture();
    fs::write(&path, &image).unwrap();
    let mut snapshot = snapshot_for(Some("vfat"), image.len() as u64);
    snapshot.path = path.to_string_lossy().into_owned();
    snapshot.eligibility = Eligibility::Provisional {
        missing: vec!["raw access denied".into()],
    };
    let cancel = CancelToken::new();
    let response = preview_media_snapshot(
        &snapshot,
        &MediaDetailRequest::ListFiles {
            partition_index: 1,
            path: "/".into(),
            max_entries: Some(8),
        },
        &cancel,
    )
    .unwrap();
    let MediaDetailResponse::Files(listing) = response else {
        panic!("expected directory listing");
    };
    assert_eq!(listing.entries[0].name, "HELLO.TXT");
    assert_eq!(listing.filesystem, "vfat");

    let preview = preview_media_snapshot(
        &snapshot,
        &MediaDetailRequest::PreviewFile {
            partition_index: 1,
            path: "/HELLO.TXT".into(),
            max_bytes: Some(5),
        },
        &cancel,
    )
    .unwrap();
    let MediaDetailResponse::File(preview) = preview else {
        panic!("expected file preview");
    };
    assert_eq!(preview.bytes, b"Hello");
    assert!(preview.truncated);

    let overview =
        preview_media_snapshot(&snapshot, &MediaDetailRequest::Overview, &cancel).unwrap();
    assert!(matches!(overview, MediaDetailResponse::Overview(_)));

    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert_eq!(
        preview_media_snapshot(&snapshot, &MediaDetailRequest::Overview, &cancelled),
        Err(MediaError::Cancelled)
    );

    let mut excluded = snapshot.clone();
    excluded.eligibility = Eligibility::Excluded {
        reasons: vec!["internal disk".into()],
    };
    assert!(matches!(
        preview_media_snapshot(&excluded, &MediaDetailRequest::Overview, &cancel),
        Err(MediaError::NotEligible(_))
    ));

    snapshot.path = "relative.img".into();
    assert!(matches!(
        preview_media_snapshot(&snapshot, &MediaDetailRequest::Overview, &cancel),
        Err(MediaError::InvalidPath(_))
    ));
}
