// SPDX-License-Identifier: BSD-3-Clause
use super::*;

fn devices() -> Vec<Device> {
    vec![
        Device::synthetic("sdc", "Generic", "MassStorageClass", 15_962_472_448, &[]),
        Device::synthetic("mmcblk1", "SD", "Card", 16 << 30, &[]),
    ]
}

#[test]
fn confirmation_accepts_only_one_exact_device_path() {
    let cards = devices();
    assert_eq!(
        confirm_destination("/dev/sdc\n", &cards)
            .unwrap()
            .map(|d| d.path.as_str()),
        Some("/dev/sdc")
    );
    for cancel in ["", "\n"] {
        assert_eq!(confirm_destination(cancel, &cards).unwrap(), None);
    }
    for bad in [
        "1\n",
        "yes\n",
        "sdc\n",
        "/dev/sdc",
        "/dev/sdc \n",
        " /dev/sdc\n",
        "/dev/sdc1\n",
        "/dev/sda\n",
        "/dev/../dev/sdc\n",
        "ERASE /dev/sdc\n",
    ] {
        assert!(confirm_destination(bad, &cards).is_err(), "{bad:?}");
    }
    assert!(confirm_destination("/dev/sdc\n", &[]).is_err());
    assert!(confirm_destination("/dev/sdc\n", &[cards[0].clone(), cards[0].clone()]).is_err());
}

#[test]
fn synthetic_device_cannot_be_written() {
    let device = Device::synthetic("sdc", "Generic", "Reader", 1 << 30, &[]);
    let error = flash_bytes(&device, &[1; 512], None, &mut |_| {}).unwrap_err();
    assert!(error.to_string().contains("no live Linux handle"));
}

#[test]
fn card_summary_uses_decimal_capacity() {
    let device = Device::synthetic("sdc", "Generic", "MassStorageClass", 15_962_472_448, &[]);
    assert_eq!(
        device.summary(),
        "/dev/sdc  Generic Mass Storage Class  15.96 GB"
    );
}

#[test]
fn deploy_requires_device_and_work() {
    let cancel = AtomicBool::new(false);
    let request = DeployRequest {
        image: PathBuf::from("/nonexistent.img"),
        overlays: Vec::new(),
        deletions: Vec::new(),
        output: None,
        flash: false,
        device: None,
    };
    assert!(run_deploy(&request, &cancel, &mut |_| {}).is_err());
}

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

#[test]
fn device_snapshot_semantics_preserve_sequence_mounts_and_signatures() {
    let mut snapshot = MediaSnapshot::synthetic(
        "sdc",
        "Generic",
        "Reader",
        16 << 30,
        MediaKind::UsbCardReader,
    );
    let base = Device::from_media_snapshot(&snapshot);
    assert!(base.same_snapshot(&Device::from_media_snapshot(&snapshot)));

    snapshot.identity.disk_sequence = Some(2);
    assert!(!base.same_snapshot(&Device::from_media_snapshot(&snapshot)));
    assert_ne!(base, Device::from_media_snapshot(&snapshot));

    snapshot.identity.disk_sequence = Some(1);
    snapshot.mounts.push(MountRecord {
        device_path: "/dev/sdc1".into(),
        mount_point: "/media/user/CARD".into(),
        mount_id: Some(1),
        file_system: Some("vfat".into()),
        read_only: None,
    });
    snapshot.mount_state = MountState::Mounted {
        points: vec!["/media/user/CARD".into()],
    };
    assert!(!base.same_snapshot(&Device::from_media_snapshot(&snapshot)));
    assert_ne!(base, Device::from_media_snapshot(&snapshot));

    snapshot.mounts.clear();
    snapshot.mount_state = MountState::Unmounted;
    let mut part = PartitionSnapshot::new("/dev/sdc1", Some(1), 2048, 8192, 512).unwrap();
    part.filesystem = Some("vfat".into());
    snapshot.partitions.push(part.clone());
    assert!(!base.same_snapshot(&Device::from_media_snapshot(&snapshot)));
    part.filesystem = Some("ufs".into());
    snapshot.partitions = vec![part];
    let mounted_snapshot = Device::from_media_snapshot(&snapshot);
    assert!(!base.same_snapshot(&mounted_snapshot));
}

#[test]
fn provisional_media_snapshot_never_becomes_a_live_write_handle() {
    let mut snapshot = MediaSnapshot::synthetic(
        "sdc",
        "Generic",
        "Reader",
        16 << 30,
        MediaKind::UsbCardReader,
    );
    snapshot.eligibility = Eligibility::Provisional {
        missing: vec!["raw access denied".into()],
    };
    let device = Device::from_media_snapshot(&snapshot);
    let error = flash_bytes(&device, &[1; 512], None, &mut |_| {}).unwrap_err();
    assert!(error.to_string().contains("no live Linux handle"));
}
