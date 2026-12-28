// SPDX-License-Identifier: BSD-3-Clause
use super::*;
use crate::media::{
    BackendOperation, CancelToken, Eligibility, EntryKind, MediaDetailRequest, MediaDetailResponse,
    MediaError, MediaEventKind, MediaKind, MediaSnapshot, MountRecord, MountState,
    PartitionSnapshot,
};
use std::fs;

fn device(name: &str, serial: &str, capacity: u64) -> MediaSnapshot {
    let mut snapshot = MediaSnapshot::synthetic(
        name,
        "Synthetic",
        "Card reader",
        capacity,
        MediaKind::UsbCardReader,
    );
    snapshot.identity.serial = Some(serial.into());
    snapshot.reader = Some(crate::media::ReaderIdentity {
        manufacturer: Some("Synthetic".into()),
        model: Some("Card reader".into()),
        serial: Some(serial.into()),
        ..crate::media::ReaderIdentity::default()
    });
    snapshot
}

fn card_with_mounts(name: &str, mounted: bool) -> MediaSnapshot {
    let mut snapshot = device(name, &format!("SERIAL-{name}"), 16 << 30);
    if mounted {
        snapshot.mount_state = MountState::Mounted {
            points: vec![format!("/media/user/{name}")],
        };
        snapshot.mounts.push(MountRecord {
            device_path: format!("/dev/{name}1"),
            mount_point: format!("/media/user/{name}"),
            mount_id: Some(9),
            file_system: Some("vfat".into()),
            read_only: Some(false),
        });
    }
    snapshot
}

#[test]
fn scripted_inventory_transitions_record_calls_and_preserve_order() {
    let mut backend = SimulatedBackend::new();
    backend.insert(device("sdc", "A", 16 << 30)).unwrap();
    backend.insert(device("sdd", "B", 32 << 30)).unwrap();
    let first = backend.inventory().unwrap();
    assert_eq!(
        first
            .media
            .iter()
            .map(|item| item.path.as_str())
            .collect::<Vec<_>>(),
        ["/dev/sdc", "/dev/sdd"]
    );
    assert_eq!(backend.call_count(BackendOperation::Inventory), 1);

    backend
        .reorder(&["/dev/sdd".into(), "/dev/sdc".into()])
        .unwrap();
    let reordered = backend.inventory().unwrap();
    assert_eq!(
        reordered
            .media
            .iter()
            .map(|item| item.path.as_str())
            .collect::<Vec<_>>(),
        ["/dev/sdd", "/dev/sdc"]
    );
    assert!(reordered.generation > first.generation);

    let mut changed = device("sdc", "A2", 16 << 30);
    changed.identity.disk_sequence = Some(7);
    backend.change(changed).unwrap();
    backend.remove("/dev/sdd").unwrap();

    let events = backend.poll_events().unwrap();
    let kinds: Vec<MediaEventKind> = events.iter().map(|event| event.kind).collect();
    assert!(kinds.contains(&MediaEventKind::Inserted));
    assert!(kinds.contains(&MediaEventKind::Reordered));
    assert!(kinds.contains(&MediaEventKind::Changed));
    assert!(kinds.contains(&MediaEventKind::Removed));

    let after = backend.inventory().unwrap();
    assert_eq!(after.media.len(), 1);
    assert_eq!(after.media[0].path, "/dev/sdc");
    assert_eq!(after.media[0].identity.serial.as_deref(), Some("A2"));
    assert_eq!(backend.call_count(BackendOperation::Inventory), 3);
    assert_eq!(backend.call_count(BackendOperation::Events), 1);
    assert_eq!(
        backend
            .calls()
            .iter()
            .filter(|call| call.path() == Some("/dev/sdd"))
            .count(),
        0
    );
}

#[test]
fn scheduled_changes_use_deterministic_virtual_time() {
    let mut backend = SimulatedBackend::new();
    let snapshot = device("sdc", "A", 16 << 30);
    backend.schedule_insert(250, snapshot.clone());
    assert!(backend.inventory().unwrap().media.is_empty());
    backend.advance_time(249).unwrap();
    assert!(backend.inventory().unwrap().media.is_empty());
    backend.advance_time(1).unwrap();
    assert_eq!(backend.inventory().unwrap().media.len(), 1);
    backend.schedule_remove(100, "/dev/sdc");
    backend.advance_time(99).unwrap();
    assert_eq!(backend.inventory().unwrap().media.len(), 1);
    backend.advance_time(1).unwrap();
    assert!(backend.inventory().unwrap().media.is_empty());
}

#[test]
fn scripted_errors_and_delayed_responses_are_typed_and_recorded() {
    let mut backend = SimulatedBackend::new();
    backend.insert(device("sdc", "A", 16 << 30)).unwrap();
    let snapshot = backend.inventory().unwrap().media[0].clone();
    backend.clear_calls();

    backend.fail_next(
        BackendOperation::Prepare,
        MediaError::Backend("scripted prepare failure".into()),
    );
    let cancelled = CancelToken::new();
    let error = backend.prepare(&snapshot, &cancelled).unwrap_err();
    assert_eq!(
        error,
        MediaError::Backend("scripted prepare failure".into())
    );

    backend.delay_next(BackendOperation::Details, 2);
    for _ in 0..2 {
        let error = backend
            .details(&snapshot, MediaDetailRequest::Overview, &cancelled)
            .unwrap_err();
        assert!(matches!(error, MediaError::Busy(_)));
    }
    let overview = backend
        .details(&snapshot, MediaDetailRequest::Overview, &cancelled)
        .unwrap();
    assert!(matches!(overview, MediaDetailResponse::Overview(_)));

    let prepared = backend.prepare(&snapshot, &cancelled).unwrap();
    backend.release(prepared);
    assert_eq!(backend.call_count(BackendOperation::Prepare), 2);
    assert_eq!(backend.call_count(BackendOperation::Details), 3);
    assert_eq!(backend.call_count(BackendOperation::Release), 1);
    assert_eq!(backend.calls().len(), 6);
}

#[test]
fn synthetic_prepare_transfer_and_release_never_open_device_nodes() {
    let mut backend = SimulatedBackend::new();
    backend.insert(device("sdc", "A", 16 << 30)).unwrap();
    let snapshot = backend.inventory().unwrap().media[0].clone();
    let cancelled = CancelToken::new();
    let prepared = backend.prepare(&snapshot, &cancelled).unwrap();
    assert_eq!(prepared.snapshot().path, "/dev/sdc");
    let image = vec![0x5a; 4096];
    let mut phases = Vec::new();
    let report = backend
        .transfer(prepared, &image, &cancelled, &mut |progress| {
            phases.push((progress.phase, progress.done_bytes, progress.total_bytes));
        })
        .unwrap();
    assert_eq!(report.written_bytes, 4096);
    assert!(report.verified);
    assert_eq!(
        phases.iter().map(|entry| entry.0).collect::<Vec<_>>(),
        [
            MediaTransferPhase::Writing,
            MediaTransferPhase::Flushing,
            MediaTransferPhase::ReadingBack,
            MediaTransferPhase::Complete,
        ]
    );
    assert!(backend.last_transfer_verified("/dev/sdc"));
    assert_eq!(backend.call_count(BackendOperation::Prepare), 1);
    assert_eq!(backend.call_count(BackendOperation::Transfer), 1);

    let second = backend.prepare(&snapshot, &cancelled).unwrap();
    backend.release(second);
    assert_eq!(backend.call_count(BackendOperation::Release), 1);
}

#[test]
fn provisional_excluded_and_unknown_media_are_not_writable_or_listed() {
    let mut backend = SimulatedBackend::new();
    let mut provisional = device("sdc", "P", 16 << 30);
    provisional.eligibility = Eligibility::Provisional {
        missing: vec!["raw access denied".into()],
    };
    backend.insert(provisional).unwrap();
    let mut excluded = device("sdd", "E", 16 << 30);
    excluded.eligibility = Eligibility::Excluded {
        reasons: vec!["ambiguous".into()],
    };
    backend.insert(excluded).unwrap();
    let mut unknown = device("sde", "U", 16 << 30);
    unknown.kind = MediaKind::Unknown;
    backend.insert(unknown).unwrap();

    let inventory = backend.inventory().unwrap();
    assert_eq!(inventory.media.len(), 1);
    assert_eq!(inventory.media[0].path, "/dev/sdc");
    assert!(inventory.media[0].eligibility.is_provisional());

    let cancelled = CancelToken::new();
    let error = backend
        .prepare(&inventory.media[0], &cancelled)
        .unwrap_err();
    assert!(matches!(error, MediaError::Provisional(_)));
    assert_eq!(backend.call_count(BackendOperation::Transfer), 0);
}

#[test]
fn denied_cards_stay_present_once_with_metadata_and_no_prompt() {
    let mut backend = SimulatedBackend::new();
    backend.insert(card_with_mounts("sdc", true)).unwrap();
    backend.insert(card_with_mounts("sdd", false)).unwrap();
    backend.deny_reads("/dev/sdc", "permission denied opening card");
    backend.deny_reads("/dev/sdd", "permission denied opening card");

    let first = backend.inventory().unwrap();
    assert_eq!(first.media.len(), 2);
    assert_eq!(first.notices.len(), 2);
    assert!(first.media[0].mount_state.is_mounted());
    assert_eq!(first.media[1].mount_state, MountState::Unmounted);
    assert_eq!(first.media[0].vendor.as_deref(), Some("Synthetic"));
    assert_eq!(
        first.media[0].reader.as_ref().unwrap().serial.as_deref(),
        Some("SERIAL-sdc")
    );

    let second = backend.inventory().unwrap();
    assert_eq!(second.media.len(), 2);
    assert_eq!(second.notices.len(), 2);
    assert!(
        second
            .notices
            .iter()
            .all(|notice| notice.operation == BackendOperation::Details)
    );
    assert_eq!(backend.call_count(BackendOperation::Inventory), 2);
    assert!(
        backend
            .calls()
            .iter()
            .all(|call| call.operation() == BackendOperation::Inventory)
    );

    let cancelled = CancelToken::new();
    assert!(matches!(
        backend.prepare(&second.media[0], &cancelled),
        Err(MediaError::PermissionDenied(_))
    ));
    assert!(matches!(
        backend.details(
            &second.media[0],
            MediaDetailRequest::ListFiles {
                partition_index: 1,
                path: "/".into(),
                max_entries: None,
            },
            &cancelled,
        ),
        Err(MediaError::PermissionDenied(_))
    ));
    assert!(matches!(
        backend.details(&second.media[0], MediaDetailRequest::Overview, &cancelled),
        Ok(MediaDetailResponse::Overview(_))
    ));
    backend.remove("/dev/sdc").unwrap();
    let after = backend.inventory().unwrap();
    assert_eq!(after.media.len(), 1);
    assert_eq!(after.notices.len(), 1);
    assert_eq!(after.media[0].path, "/dev/sdd");
}

fn fat16_bytes() -> Vec<u8> {
    let mut fat = vec![0u8; 5000 * 512];
    fat[0] = 0xeb;
    fat[1] = 0x3c;
    fat[2] = 0x90;
    fat[11..13].copy_from_slice(&512u16.to_le_bytes());
    fat[13] = 1;
    fat[14..16].copy_from_slice(&1u16.to_le_bytes());
    fat[16] = 1;
    fat[17..19].copy_from_slice(&16u16.to_le_bytes());
    fat[19..21].copy_from_slice(&5000u16.to_le_bytes());
    fat[21] = 0xf8;
    fat[22..24].copy_from_slice(&20u16.to_le_bytes());
    fat[43..54].copy_from_slice(b"TESTVOL    ");
    fat[510..512].copy_from_slice(&[0x55, 0xaa]);
    fat[512 + 2 * 2..512 + 2 * 2 + 2].copy_from_slice(&0xffffu16.to_le_bytes());
    let root = 21 * 512;
    let entry = &mut fat[root..root + 32];
    entry[..11].copy_from_slice(b"HELLO   TXT");
    entry[11] = 0x20;
    entry[26..28].copy_from_slice(&2u16.to_le_bytes());
    entry[28..32].copy_from_slice(&5u32.to_le_bytes());
    fat[22 * 512..22 * 512 + 5].copy_from_slice(b"hello");
    fat
}

#[test]
fn read_only_fixture_details_revalidate_identity_and_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("fat.img");
    fs::write(&fixture, fat16_bytes()).unwrap();
    let mut snapshot = device("sdc", "A", 5000 * 512);
    let mut part = PartitionSnapshot::new("/dev/sdc1", Some(1), 0, 5000, 512).unwrap();
    part.filesystem = Some("vfat".into());
    snapshot.partitions = vec![part];

    let mut backend = SimulatedBackend::new();
    backend.insert(snapshot).unwrap();
    backend.attach_fixture("/dev/sdc", &fixture).unwrap();
    let listed = backend.inventory().unwrap();
    let current = listed.media[0].clone();
    let cancelled = CancelToken::new();

    let details = backend
        .details(
            &current,
            MediaDetailRequest::ListFiles {
                partition_index: 1,
                path: "/".into(),
                max_entries: None,
            },
            &cancelled,
        )
        .unwrap();
    let MediaDetailResponse::Files(listing) = details else {
        panic!("expected fixture listing");
    };
    assert_eq!(listing.entries[0].name, "HELLO.TXT");
    assert_eq!(listing.entries[0].kind, EntryKind::File);
    assert!(
        listing
            .entries
            .iter()
            .all(|entry| !entry.name.chars().any(char::is_control))
    );

    let overview = backend
        .details(&current, MediaDetailRequest::Overview, &cancelled)
        .unwrap();
    let MediaDetailResponse::Overview(overview) = overview else {
        panic!("expected overview");
    };
    assert_eq!(overview.capacity_bytes, Some(5000 * 512));
    assert_eq!(overview.partitions[0].sector_size_bytes, 512);
    assert_eq!(overview.partitions[0].size_bytes, 5000 * 512);
    assert_eq!(overview.reader, current.reader);
    assert_eq!(overview.media_identity, current.identity);
    let partitions = backend
        .details(&current, MediaDetailRequest::Partitions, &cancelled)
        .unwrap();
    let MediaDetailResponse::Partitions(partitions) = partitions else {
        panic!("expected partitions");
    };
    assert_eq!(partitions[0].filesystem.as_deref(), Some("vfat"));

    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert!(matches!(
        backend.details(
            &current,
            MediaDetailRequest::PreviewFile {
                partition_index: 1,
                path: "/HELLO.TXT".into(),
                max_bytes: None,
            },
            &cancelled,
        ),
        Err(MediaError::Cancelled)
    ));

    backend.remove_after_next_details("/dev/sdc");
    let error = backend
        .details(
            &current,
            MediaDetailRequest::PreviewFile {
                partition_index: 1,
                path: "/HELLO.TXT".into(),
                max_bytes: None,
            },
            &CancelToken::new(),
        )
        .unwrap_err();
    assert!(matches!(error, MediaError::StaleSnapshot(_)));
    assert!(backend.inventory().unwrap().media.is_empty());

    assert!(backend.calls().iter().all(|call| matches!(
        call.operation(),
        BackendOperation::Inventory | BackendOperation::Details
    )));
}

#[test]
fn replaced_or_removed_media_invalidates_old_snapshots_and_prepared_sessions() {
    let mut backend = SimulatedBackend::new();
    backend.insert(device("sdc", "A", 16 << 30)).unwrap();
    let old = backend.inventory().unwrap().media[0].clone();
    assert!(backend.prepare(&old, &CancelToken::new()).is_ok());
    backend.remove("/dev/sdc").unwrap();
    assert!(matches!(
        backend.prepare(&old, &CancelToken::new()),
        Err(MediaError::StaleSnapshot(_))
    ));

    let mut replacement = device("sdc", "B", 16 << 30);
    replacement.identity.disk_sequence = Some(2);
    backend.insert(replacement).unwrap();
    let current = backend.inventory().unwrap().media[0].clone();
    assert!(!old.same_snapshot(&current));
    assert!(matches!(
        backend.details(&old, MediaDetailRequest::Overview, &CancelToken::new()),
        Err(MediaError::StaleSnapshot(_))
    ));
}
