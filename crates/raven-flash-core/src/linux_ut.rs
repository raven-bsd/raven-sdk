// SPDX-License-Identifier: BSD-3-Clause
use super::*;

#[test]
fn exact_path_is_the_only_confirmation() {
    let mut second = card();
    second.name = "sdc".into();
    let cards = [card(), second];
    assert_eq!(destination("/dev/sdc\n", &cards).unwrap(), Some(&cards[1]));
    assert_eq!(
        destination("/dev/mmcblk1\n", &cards).unwrap(),
        Some(&cards[0])
    );
    for cancel in ["", "\n"] {
        assert_eq!(destination(cancel, &cards).unwrap(), None);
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
        assert!(destination(bad, &cards).is_err(), "{bad:?}");
    }
    assert!(destination("/dev/sdc\n", &[]).is_err());
    assert!(destination("/dev/mmcblk1\n", &[card(), card()]).is_err());
}

#[test]
fn compact_summary_only_shows_path_model_and_decimal_capacity() {
    let mut c = card();
    c.name = "sdc".into();
    c.vendor = "Generic".into();
    c.model = "MassStorageClass".into();
    c.capacity = 15_962_472_448;
    assert_eq!(
        c.summary(),
        "/dev/sdc  Generic Mass Storage Class  15.96 GB"
    );
    c.model = "SD_Reader\n".into();
    c.capacity = 512_000_000;
    assert_eq!(c.summary(), "/dev/sdc  Generic SD Reader  512.00 MB");
}

#[test]
fn protected_parents_include_recursive_backing_storage() {
    let mut ids = BTreeSet::new();
    protect("253:0", &mut ids, &|id| {
        Ok(match id {
            "253:0" => vec!["9:0".into()],
            "9:0" => vec!["179:9".into(), "8:1".into()],
            _ => vec![],
        })
    })
    .unwrap();
    assert!(eligible(&card(), &ids).is_err());
    assert!(protect("8:99", &mut ids, &|_| bail!("missing sysfs")).is_err());
}

const PARENT: &str = "E:ID_BUS=usb\nE:ID_SERIAL_SHORT=000000001209\nE:ID_VENDOR_ID=05e3\nE:ID_MODEL_ID=0748\nE:ID_MODEL_FROM_DATABASE=All-in-One Cardreader";
const DISK: &str = "E:ID_BUS=usb\nE:ID_SERIAL_SHORT=000000001209\nE:ID_VENDOR_ID=05e3\nE:ID_MODEL_ID=0748\nE:ID_TYPE=disk\nE:ID_USB_DRIVER=usb-storage\nE:ID_USB_INTERFACES=:080650:\nE:ID_INSTANCE=0:1";

fn slots() -> Vec<Slot> {
    [0, 31176704, 0, 0]
        .into_iter()
        .enumerate()
        .map(|(lun, sectors)| Slot {
            lun: lun as u64,
            dev: format!("8:{}", (lun + 1) * 16),
            sectors,
            removable: true,
        })
        .collect()
}

#[test]
fn multi_slot_reader_uses_topology_and_media_not_usb_ids() {
    let mut group = slots();
    let check = |disk: &str, parent: &str, slots: &[Slot]| {
        reader(disk, parent, "000000001209", slots, "8:32")
    };
    check(DISK, PARENT, &group).unwrap();
    let no_db = PARENT.split("\nE:ID_MODEL_FROM_DATABASE=").next().unwrap();
    check(&format!("{DISK}\nE:ID_DRIVE_FLASH_SD=1"), no_db, &group).unwrap();
    check(
        DISK,
        &format!("{no_db}\nE:ID_MODEL=USB_Card_Reader"),
        &group,
    )
    .unwrap();
    assert!(check(DISK, no_db, &group).is_err());
    group[1].sectors = 456789;
    group[1].lun = 7;
    group.reverse();
    check(
        &DISK
            .replace("05e3", "abcd")
            .replace("0748", "9876")
            .replace("0:1", "0:7"),
        &PARENT.replace("05e3", "abcd").replace("0748", "9876"),
        &group,
    )
    .unwrap();
    assert!(check(DISK, PARENT, &group).is_err());
    assert!(reader(DISK, PARENT, "wrong", &slots(), "8:32").is_err());
    assert!(reader(DISK, PARENT, "000000001209", &slots(), "8:16").is_err());
}

#[test]
fn reject_ambiguous_usb_storage_even_with_sd_udev_label() {
    let check = |disk: &str, parent: &str, slots: &[Slot]| {
        reader(disk, parent, "000000001209", slots, "8:32")
    };
    let sd = format!("{DISK}\nE:ID_DRIVE_FLASH_SD=1");
    let single = &slots()[1..2];
    check(&sd, PARENT, single).unwrap();
    assert!(check(DISK, PARENT, single).is_err());
    assert!(check(DISK, &PARENT.replace("Cardreader", "Enclosure"), &slots()).is_err());
    assert!(
        check(
            &sd,
            &PARENT.replace("All-in-One Cardreader", "S101 4TB SSD"),
            single
        )
        .is_err()
    );
    for extra in [
        "E:ID_ATA=1",
        "E:ID_DRIVE_EXTERNAL=1",
        "E:ID_DRIVE_THUMB=1",
        "E:ID_DRIVE_FLASH_CF=1",
    ] {
        assert!(check(&format!("{sd}\n{extra}"), PARENT, single).is_err());
    }
    let mut both = slots();
    both[2].sectors = 1;
    assert!(check(DISK, PARENT, &both).is_err());
    let mut fixed = slots();
    fixed[0].removable = false;
    assert!(check(DISK, PARENT, &fixed).is_err());
    let mut duplicate = slots();
    duplicate[0].lun = 1;
    assert!(check(DISK, PARENT, &duplicate).is_err());
}

#[test]
fn compare_kernel_partitions_without_filtering_boot_flags_or_types() {
    use std::os::unix::fs::FileExt;
    let file = tempfile::tempfile().unwrap();
    file.set_len(16 << 20).unwrap();
    let mut sector = [0u8; 512];
    sector[510..].copy_from_slice(&[0x55, 0xaa]);
    sector[450] = 0x0c;
    sector[454..458].copy_from_slice(&2048u32.to_le_bytes());
    sector[458..462].copy_from_slice(&8192u32.to_le_bytes());
    file.write_all_at(&sector, 0).unwrap();
    assert!(partitions(&file, &[]).is_err());
    assert!(partitions(&file, &card().children).is_ok());
    sector[446] = 0x80;
    file.write_all_at(&sector, 0).unwrap();
    assert!(partitions(&file, &card().children).is_ok());
    sector[446] = 0;
    sector[450] = 0xef;
    file.write_all_at(&sector, 0).unwrap();
    assert!(partitions(&file, &card().children).is_ok());
    sector[450] = 0x99;
    file.write_all_at(&sector, 0).unwrap();
    assert!(partitions(&file, &card().children).is_ok());
}

#[test]
fn empty_regular_file_has_no_signature() {
    let f = tempfile::tempfile().unwrap();
    f.set_len(8 * 1024 * 1024).unwrap();
    assert_eq!(signature(&f, 0, 16384).unwrap(), "");
}

fn card() -> Card {
    Card {
        name: "mmcblk1".into(),
        dev: "179:8".into(),
        capacity: 16 << 30,
        seq: 22,
        path: "/sys/devices/platform/mmc_host/mmc1/mmc1:aaaa/block/mmcblk1".into(),
        vendor: "0x11".into(),
        model: "SD".into(),
        serial: "0x987".into(),
        medium: Medium::Sd("a".repeat(32)),
        removable: true,
        read_only: false,
        children: vec![Node {
            name: "mmcblk1p1".into(),
            dev: "179:9".into(),
            start: 2048,
            len: 8192,
            signature: "vfat".into(),
            ..Node::default()
        }],
        ..Card::default()
    }
}

const HOST: &str = "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n";
const DESKTOP: &str = "2 1 179:9 / /media/user/Raven\\040BSD rw shared:3 - ufs /dev/mmcblk1p1 rw\n";

#[test]
fn refresh_only_prepares_a_unique_or_explicitly_selected_card() {
    let mut first = card();
    first.mounts = mounted(DESKTOP, &[]).unwrap();
    assert_eq!(
        refresh_target(std::slice::from_ref(&first), None).unwrap(),
        Some(&first)
    );
    let mut other = card();
    other.name = "mmcblk2".into();
    other.seq += 1;
    let cards = [first, other];
    assert!(refresh_target(&cards, None).is_err());
    assert_eq!(
        refresh_target(&cards, Some(("mmcblk1", 22))).unwrap(),
        Some(&cards[0])
    );
    assert!(refresh_target(&cards, Some(("mmcblk1", 23))).is_err());
    assert!(refresh_target(&[], None).unwrap().is_none());
}

#[test]
fn permission_denial_can_only_be_resolved_by_a_matching_authorized_probe() {
    let denied = |_: &mut Card| Err(io::Error::from_raw_os_error(libc::EACCES).into());
    let authorize = |path: &str, key: &str| {
        assert_eq!(path, "/dev/mmcblk1");
        assert_eq!(key, fingerprint(&card()).unwrap());
        fingerprint(&card())
    };
    let (devices, notes) = probe_inventory(vec![card()], denied, |_| Ok(card()), authorize);
    assert_eq!(devices.len(), 1);
    assert!(devices[0].authorized_identity().is_some());
    assert!(notes.is_empty());
    let (devices, notes) = probe_inventory(
        vec![card()],
        denied,
        |_| {
            let mut replacement = card();
            replacement.seq += 1;
            Ok(replacement)
        },
        authorize,
    );
    assert!(devices.is_empty());
    assert!(notes[0].contains("changed"));
    let (devices, notes) = probe_inventory(
        vec![card()],
        denied,
        |_| panic!("denied"),
        |_, _| bail!("cancelled"),
    );
    assert!(devices.is_empty());
    assert!(notes[0].contains("cancelled"));
    let (devices, _) = probe_inventory(
        vec![card()],
        |_| bail!("busy"),
        |_| panic!("busy"),
        |_, _| panic!("must not elevate"),
    );
    assert!(devices.is_empty());
}

#[test]
fn privileged_probe_does_not_create_a_local_write_handle() {
    let candidate = card();
    for bad in ["", "permission denied", "/dev/mmcblk1", &"z".repeat(64)] {
        assert!(authorized_device(candidate.clone(), bad.into()).is_err());
    }
    let key = fingerprint(&candidate).unwrap();
    let device = authorized_device(candidate.clone(), key.clone()).unwrap();
    assert_eq!(
        device.authorized_identity().unwrap(),
        format!("mmcblk1:22:{key}")
    );
    assert!(device.card.is_none());
    assert_eq!(device.path, candidate.device_path());
    for alter in [
        |c: &mut Card| c.seq += 1,
        |c: &mut Card| c.serial.push('2'),
        |c: &mut Card| c.children[0].signature.clear(),
        |c: &mut Card| c.children[0].len += 1,
        |c: &mut Card| c.mounts = mounted(DESKTOP, &[]).unwrap(),
    ] {
        let mut changed = candidate.clone();
        alter(&mut changed);
        assert_ne!(fingerprint(&changed).unwrap(), key);
    }
}

#[test]
fn session_rechecks_only_selected_card_and_preserves_probe_errors() {
    let token = authorized_device(card(), fingerprint(&card()).unwrap()).unwrap();
    let id = token.authorized_identity().unwrap();
    let mut other = card();
    other.name = "mmcblk2".into();
    let selected = recheck(vec![other, card()], id, |c| {
        assert_eq!(c.name, "mmcblk1");
        Ok(())
    })
    .unwrap();
    assert_eq!(selected.path, "/dev/mmcblk1");
    let error = recheck(vec![card()], id, |_| bail!("exclusive access unavailable")).unwrap_err();
    assert!(format!("{error:#}").contains("exclusive access unavailable"));
    let mut changed = card();
    changed.seq += 1;
    assert!(recheck(vec![changed], id, |_| panic!("replaced")).is_err());
    assert!(
        recheck(vec![card()], id, |c| {
            c.children[0].signature.clear();
            Ok(())
        })
        .is_err()
    );
}

#[test]
fn authorization_is_bound_to_the_media_and_mount_snapshot() {
    let mut original = card();
    original.mounts = mounted(DESKTOP, &[]).unwrap();
    let mut changed = original.clone();
    changed.mounts[0].id += 1;
    assert_ne!(identity(&original), identity(&changed));
    changed = original.clone();
    changed.seq += 1;
    assert_ne!(identity(&original), identity(&changed));
    assert!(permission_denied(
        &anyhow::Error::from(io::Error::from_raw_os_error(libc::EACCES)).context("probe")
    ));
    assert!(!permission_denied(
        &io::Error::from_raw_os_error(libc::EBUSY).into()
    ));
}

fn mounted(extra: &str, busy: &[&str]) -> Result<Vec<Mount>> {
    let protected = busy.iter().map(|dev| dev.to_string()).collect();
    mount_plan(&card(), &format!("{HOST}{extra}"), protected, &|dev| {
        Ok(match dev {
            "179:9" => vec!["179:8".into()],
            "253:0" => vec!["179:9".into()],
            _ => vec![],
        })
    })
}

#[test]
fn desktop_mount_is_planned_only_for_the_identified_card() {
    let other = "3 1 8:17 / /media/user/Other rw - vfat /dev/sdb1 rw\n";
    assert!(mounted(other, &[]).unwrap().is_empty());
    for base in ["/media", "/run/media"] {
        let line = DESKTOP.replace("/media", base);
        let plan = mounted(&format!("{line}{other}"), &[]).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].dev, "179:9");
        assert_eq!(plan[0].path, format!("{base}/user/Raven BSD"));
    }
}

#[test]
fn protect_host_swap_layered_and_ambiguous_mounts() {
    for path in [
        "/",
        "/boot",
        "/boot/efi",
        "/efi",
        "/home",
        "/var",
        "/media",
        "/media-old/usb",
    ] {
        assert!(
            mounted(&DESKTOP.replace("/media/user/Raven\\040BSD", path), &[]).is_err(),
            "{path}"
        );
    }
    for dev in ["179:8", "179:9"] {
        assert!(mounted(DESKTOP, &[dev]).is_err());
    }
    for line in [
        DESKTOP.replace(" / /media", " /subdir /media"),
        DESKTOP.replace("/dev/mmcblk1p1", "/dev/other"),
        DESKTOP.repeat(2),
        format!("{DESKTOP}3 1 253:0 / /home rw - ext4 /dev/dm-0 rw\n"),
        format!("{DESKTOP}3 2 0:44 / /media/user/Raven\\040BSD/tmp rw - tmpfs tmpfs rw\n"),
        format!("{DESKTOP}3 1 8:17 / /media/user/Raven\\040BSD rw - ext4 /dev/sdb1 rw\n"),
    ] {
        assert!(mounted(&line, &[]).is_err(), "{line}");
    }
}

#[test]
fn both_card_partitions_are_rechecked_before_each_unmount() {
    let mut selected = card();
    selected.children.push(Node {
        name: "mmcblk1p2".into(),
        dev: "179:10".into(),
        ..Node::default()
    });
    let second = "3 1 179:10 / /media/user/ROOT rw - ufs /dev/mmcblk1p2 rw\n";
    selected.mounts = mount_plan(
        &selected,
        &format!("{HOST}{DESKTOP}{second}"),
        BTreeSet::new(),
        &|_| Ok(vec![]),
    )
    .unwrap();
    let mut after_first = selected.clone();
    after_first.mounts.pop();
    let mut snapshots = [selected.clone(), after_first].into_iter();
    let mut removed = Vec::new();
    let ready = selected
        .prepare(
            || snapshots.next().context("unexpected probe"),
            |mount| {
                removed.push(mount.dev.clone());
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(removed, ["179:10", "179:9"]);
    assert!(ready.mounts.is_empty());
}

#[test]
fn preparation_stops_on_replacement_remount_or_busy_filesystem() {
    let mut selected = card();
    selected.mounts = mounted(DESKTOP, &[]).unwrap();
    let mut changed = selected.clone();
    changed.seq += 1;
    assert!(
        selected
            .prepare(|| Ok(changed.clone()), |_| panic!("replacement"))
            .is_err()
    );
    changed = selected.clone();
    changed.mounts[0].id += 1;
    assert!(
        selected
            .prepare(|| Ok(changed.clone()), |_| panic!("remount"))
            .is_err()
    );
    assert!(
        selected
            .prepare(|| Ok(selected.clone()), |_| bail!("busy"))
            .is_err()
    );
    let mut unmounted = Vec::new();
    let ready = selected
        .prepare(
            || Ok(selected.clone()),
            |mount| {
                unmounted.push(mount.clone());
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(unmounted, selected.mounts);
    assert!(ready.mounts.is_empty());
    assert!(same(&ready, Some(&selected)).is_err());
    ready
        .prepare(|| panic!("no mounts"), |_| panic!("no unmount"))
        .unwrap();
}

#[test]
fn identified_sd_is_eligible_but_ambiguous_reader_is_not() {
    let mut c = card();
    assert!(eligible(&c, &BTreeSet::new()).is_ok());
    c.medium = Medium::Unknown;
    assert!(eligible(&c, &BTreeSet::new()).is_err());
    c.medium = Medium::UsbSd;
    c.path = "/sys/devices/pci0000:00/usb1/1-3/host2/target2:0:0/2:0:0:0/block/sdb".into();
    c.name = "sdb".into();
    assert!(eligible(&c, &BTreeSet::new()).is_ok());
    c.serial.clear();
    assert!(eligible(&c, &BTreeSet::new()).is_err());
}

#[test]
fn refuse_critical_mount_swap_and_stacked_descendants() {
    for id in ["179:8", "179:9"] {
        assert!(eligible(&card(), &BTreeSet::from([id.into()])).is_err());
    }
    for sig in [
        "LVM2_member",
        "linux_raid_member",
        "mpath_member",
        "swap",
        "crypto_LUKS",
        "zfs_member",
        "unrecognized",
    ] {
        let mut c = card();
        c.children[0].signature = sig.into();
        assert!(eligible(&c, &BTreeSet::new()).is_ok(), "{sig}");
        c.children[0].busy = true;
        assert!(eligible(&c, &BTreeSet::new()).is_err(), "{sig}");
    }
    for depth in 0..3 {
        let mut c = card();
        let mut n = &mut c.children[0];
        for _ in 0..depth {
            n.children.push(Node {
                dev: "253:1".into(),
                ..Node::default()
            });
            n = &mut n.children[0];
        }
        n.busy = true;
        assert!(eligible(&c, &BTreeSet::new()).is_err());
    }
}

#[test]
fn reject_internal_virtual_nas_san_and_development_storage() {
    for path in [
        "virtual/block/loop0",
        "virtual/block/dm-0",
        "pci/nvme",
        "pci/ata1",
        "platform/host/sas",
        "pci/iscsi/session4",
        "fc_host",
        "nvme-fabrics",
        "virtio",
        "virtual/block/nbd0",
        "virtual/block/md0",
        "pci/usb1/external-ssd",
    ] {
        let mut c = card();
        c.path = format!("/sys/devices/{path}");
        assert!(eligible(&c, &BTreeSet::new()).is_err(), "{path}");
    }
    let mut c = card();
    c.medium = Medium::Unknown;
    c.path = "/sys/devices/pci/usb1/block/sda".into();
    assert!(eligible(&c, &BTreeSet::new()).is_err());
}

#[test]
fn identity_change_or_removal_invalidates_confirmation() {
    let selected = card();
    let mut replacement = selected.clone();
    replacement.seq += 1;
    assert!(same(&selected, Some(&replacement)).is_err());
    replacement = selected.clone();
    replacement.serial.push('2');
    assert!(same(&selected, Some(&replacement)).is_err());
    assert!(same(&selected, None).is_err());
}

#[test]
fn refuse_ambiguous_reader_identity() {
    let first = card();
    let mut other = first.clone();
    other.name = "mmcblk2".into();
    other.seq += 1;
    assert!(unique(&[first.clone(), other]).is_err());
    assert!(unique(&[first]).is_ok());
}

fn stick_evidence() -> UsbStickEvidence {
    UsbStickEvidence {
        vendor_id: "1234".into(),
        product_id: "5678".into(),
        model: "Reviewed Flash".into(),
        serial: "RVFLASH-0001".into(),
        id_type_disk: true,
        usb_storage_driver: true,
        mass_storage_interface: true,
        thumb: true,
        conflicts: Vec::new(),
    }
}

fn stick_card(evidence: UsbStickEvidence) -> Card {
    let mut card = card();
    card.name = "sdb".into();
    card.dev = "8:16".into();
    card.path = "/sys/devices/pci0000:00/usb1/1-1/host1/target1:0:0/1:0:0:0/block/sdb".into();
    card.vendor = "Reviewed".into();
    card.model = "Reviewed Flash".into();
    card.serial = "RVFLASH-0001".into();
    card.medium = Medium::UsbStick;
    card.usb_stick = Some(evidence);
    card.children.clear();
    card
}

#[test]
fn evidence_classifier_covers_sd_readers_sticks_and_lookalikes() {
    let active = BTreeSet::new();
    // Native SD and the existing supported reader rules stay positive.
    assert!(eligible(&card(), &active).is_ok());
    let sd = format!("{DISK}\nE:ID_DRIVE_FLASH_SD=1");
    let single = &slots()[1..2];
    assert!(reader(&sd, PARENT, "000000001209", single, "8:32").is_ok());
    assert!(reader(DISK, PARENT, "000000001209", single, "8:32").is_err());
    let mut empty = slots();
    empty[1].sectors = 0;
    assert!(reader(DISK, PARENT, "000000001209", &empty, "8:32").is_err());
    let mut ambiguous = slots();
    ambiguous[2].sectors = 1;
    assert!(reader(DISK, PARENT, "000000001209", &ambiguous, "8:32").is_err());

    let policy = [ReviewedUsbStick {
        vendor_id: "1234",
        product_id: "5678",
        model: "Reviewed Flash",
        serial_prefix: "RVFLASH-",
        required_property: "ID_DRIVE_THUMB=1",
    }];
    let evidence = stick_evidence();
    assert!(classify_usb_stick(&evidence, &policy).is_ok());
    let stick = stick_card(evidence.clone());
    assert!(classify_evidence(&stick, &active, &policy).is_ok());
    // No reviewed hardware fixture exists in the default policy: unknown
    // sticks stay excluded rather than gaining a general USB allow rule.
    assert!(classify_evidence(&stick, &active, REVIEWED_USB_STICKS).is_err());
    assert!(eligible(&stick, &active).is_err());

    // Transport, removable, capacity, vendor or product strings alone never suffice.
    let mut bare = evidence.clone();
    bare.thumb = false;
    bare.id_type_disk = false;
    assert!(classify_usb_stick(&bare, &policy).is_err());
    let mut no_flags = evidence.clone();
    no_flags.usb_storage_driver = false;
    assert!(classify_usb_stick(&no_flags, &policy).is_err());
    let mut no_thumb = evidence.clone();
    no_thumb.thumb = false;
    assert!(classify_usb_stick(&no_thumb, &policy).is_err());
    let mut wrong_serial = evidence.clone();
    wrong_serial.serial = "OTHER-1".into();
    assert!(classify_usb_stick(&wrong_serial, &policy).is_err());
    let mut lookalike = evidence.clone();
    lookalike.conflicts.push("model contains ssd".into());
    assert!(classify_usb_stick(&lookalike, &policy).is_err());
    let mut bridge = card();
    bridge.path = "/sys/devices/pci0000:00/usb1/1-1/host1/target1:0:0/1:0:0:0/block/sdb".into();
    bridge.medium = Medium::UsbStick;
    bridge.usb_stick = Some(UsbStickEvidence {
        model: "SATA SSD Bridge".into(),
        conflicts: vec!["model contains ssd".into()],
        ..evidence
    });
    assert!(classify_evidence(&bridge, &active, &policy).is_err());
}

#[test]
fn excluded_storage_fixtures_fail_closed_without_opening_devices() {
    let policy: &[ReviewedUsbStick] = &[];
    let active = BTreeSet::new();
    for tag in [
        "virtual/block/dm-0",
        "pci/nvme",
        "pci/ata1",
        "platform/host/sas",
        "pci/iscsi/session4",
        "fc_host",
        "virtio",
        "virtual/block/nbd0",
        "virtual/block/md0",
    ] {
        let mut card = card();
        card.path = format!("/sys/devices/{tag}");
        assert!(classify_evidence(&card, &active, policy).is_err(), "{tag}");
    }
    let mutates: [fn(&mut Card); 10] = [
        |card| card.read_only = true,
        |card| card.removable = false,
        |card| card.serial = "000".into(),
        |card| card.children[0].busy = true,
        |card| {
            card.children[0].signature = "LVM2_member".into();
            card.children[0].busy = true;
        },
        |card| {
            card.children[0].signature = "linux_raid_member".into();
            card.children[0].busy = true;
        },
        |card| card.whole.busy = true,
        |card| card.medium = Medium::Unknown,
        |card| {
            card.medium = Medium::UsbStick;
            card.path =
                "/sys/devices/pci0000:00/usb1/1-1/host1/target1:0:0/1:0:0:0/block/sdb".into();
            card.usb_stick = None;
        },
        |card| card.vendor.clear(),
    ];
    for mutate in mutates {
        let mut card = card();
        mutate(&mut card);
        assert!(classify_evidence(&card, &active, policy).is_err());
    }
    let active = BTreeSet::from(["179:8".into(), "179:9".into()]);
    assert!(classify_evidence(&card(), &active, policy).is_err());
    let layered = BTreeSet::from(["253:0".into(), "179:8".into()]);
    assert!(classify_evidence(&card(), &layered, policy).is_err());
}

#[test]
fn passive_eacces_inventory_lists_mounted_and_unmounted_cards_once_without_prompt() {
    let mut mounted_card = card();
    mounted_card.mounts = mounted(DESKTOP, &[]).unwrap();
    let unmounted_card = card();
    let mut probes = 0usize;
    let result = passive_inventory(vec![mounted_card, unmounted_card], |_| {
        probes += 1;
        Err(io::Error::from_raw_os_error(libc::EACCES).into())
    });
    assert_eq!(probes, 2);
    assert_eq!(result.devices.len(), 2);
    assert_eq!(result.snapshots.len(), 2);
    assert_eq!(result.notices.len(), 2);
    assert!(result.notes.is_empty(), "EACCES is not a repeated banner");
    assert!(result.snapshots[0].mount_state.is_mounted());
    assert_eq!(
        result.snapshots[1].mount_state,
        crate::media::MountState::Unmounted
    );
    assert_eq!(result.snapshots[0].vendor.as_deref(), Some("0x11"));
    assert_eq!(result.snapshots[0].capacity_bytes, Some(16 << 30));
    assert!(
        result
            .snapshots
            .iter()
            .all(|snapshot| snapshot.eligibility.is_provisional())
    );
    assert!(
        result
            .devices
            .iter()
            .all(|device| device.card.is_none() && device.authorized_identity().is_none())
    );
    let error = crate::flash_bytes(&result.devices[0], &[1u8; 512], None, &mut |_| {}).unwrap_err();
    assert!(error.to_string().contains("no live Linux handle"));
    assert_eq!(
        result.notices[0].device_path.as_deref(),
        Some("/dev/mmcblk1")
    );
    assert_eq!(
        result.notices[0].message,
        "raw access denied; authorize an explicit operation for details"
    );
}

#[test]
fn passive_metadata_snapshot_has_explicit_units_and_separate_identities() {
    let mut reader_card = card();
    reader_card.name = "sdb".into();
    reader_card.path =
        "/sys/devices/pci0000:00/usb1/1-1/host1/target1:0:0/1:0:0:0/block/sdb".into();
    reader_card.medium = Medium::UsbSd;
    reader_card.vendor = "Genesys Logic".into();
    reader_card.model = "All-in-One Cardreader".into();
    reader_card.serial = "000000001209".into();
    reader_card.usb_id = "05e3:0748".into();
    reader_card.sector_size = 512;
    reader_card.slots = slots();
    let snapshot = snapshot_from_card(
        &reader_card,
        3,
        crate::media::Eligibility::Provisional {
            missing: vec!["raw access denied".into()],
        },
    );
    assert_eq!(snapshot.generation, 3);
    assert_eq!(snapshot.kind, crate::media::MediaKind::UsbCardReader);
    assert_eq!(snapshot.partitions[0].start_lba, 2048);
    assert_eq!(snapshot.partitions[0].sector_count, 8192);
    assert_eq!(snapshot.partitions[0].sector_size_bytes, 512);
    assert_eq!(snapshot.partitions[0].start_bytes, 2048 * 512);
    assert_eq!(snapshot.partitions[0].size_bytes, 8192 * 512);
    assert_eq!(snapshot.partitions[0].filesystem.as_deref(), Some("vfat"));
    let reader = snapshot.reader.as_ref().unwrap();
    assert_eq!(reader.serial.as_deref(), Some("000000001209"));
    assert_eq!(reader.usb_identifier.as_deref(), Some("05e3:0748"));
    assert_eq!(reader.slot_count, Some(4));
    assert_eq!(
        snapshot.identity.serial, None,
        "medium identity stays separate"
    );
    assert_eq!(snapshot.identity.disk_sequence, Some(22));
    assert_eq!(snapshot.logical_sector_size_bytes, Some(512));
    assert_eq!(
        format!("{:?}", snapshot.backend),
        "BackendIdentity(<opaque>)"
    );
}
