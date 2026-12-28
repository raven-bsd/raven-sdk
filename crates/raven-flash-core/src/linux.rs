// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors
// Migrated from RavenBSD tools/raven-flash (Linux safety backend).
//! Linux sysfs topology, udev card classification and pinned block handles.
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
};

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
enum Medium {
    Sd(String),
    UsbSd,
    UsbStick,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct Slot {
    lun: u64,
    dev: String,
    sectors: u64,
    removable: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
struct Node {
    name: String,
    dev: String,
    start: u64,
    len: u64,
    signature: String,
    busy: bool,
    children: Vec<Node>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
struct UsbStickEvidence {
    vendor_id: String,
    product_id: String,
    model: String,
    serial: String,
    id_type_disk: bool,
    usb_storage_driver: bool,
    mass_storage_interface: bool,
    thumb: bool,
    conflicts: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Card {
    pub name: String,
    dev: String,
    pub capacity: u64,
    pub seq: u64,
    path: String,
    vendor: String,
    model: String,
    pub serial: String,
    medium: Medium,
    slots: Vec<Slot>,
    usb_id: String,
    removable: bool,
    read_only: bool,
    sector_size: u32,
    usb_stick: Option<UsbStickEvidence>,
    whole: Node,
    table: String,
    children: Vec<Node>,
    mounts: Vec<Mount>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct Mount {
    id: u64,
    dev: String,
    path: String,
}

fn unused(node: &Node, active: &BTreeSet<String>) -> Result<()> {
    ensure!(
        !node.busy && !active.contains(&node.dev),
        "{} mounted, swap, or layered storage",
        node.dev
    );
    for child in &node.children {
        unused(child, active)?;
    }
    Ok(())
}

/// Reviewed positive USB flash-drive evidence.
///
/// No verified hardware fixture exists in this SDK checkout, so the default
/// policy is intentionally empty. Unknown USB sticks remain excluded; only
/// an explicit reviewed VID/PID + model + serial prefix + corroborating
/// descriptor entry can grant eligibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReviewedUsbStick {
    vendor_id: &'static str,
    product_id: &'static str,
    model: &'static str,
    serial_prefix: &'static str,
    required_property: &'static str,
}

const REVIEWED_USB_STICKS: &[ReviewedUsbStick] = &[];

impl UsbStickEvidence {
    fn has_property(&self, property: &str) -> bool {
        match property {
            "ID_DRIVE_THUMB=1" => self.thumb,
            _ => false,
        }
    }
}

fn usb_stick_evidence(
    info: &str,
    parent: &str,
    serial: &str,
    model: &str,
    vendor_id: &str,
    product_id: &str,
) -> UsbStickEvidence {
    let combined = format!("{info}\n{parent}");
    let has = |value: &str| combined.lines().any(|line| line == value);
    let property = |key: &str| {
        combined
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap_or("")
            .to_owned()
    };
    let mut conflicts = Vec::new();
    for tag in [
        "E:ID_ATA=1",
        "E:ID_CDROM=1",
        "E:ID_DRIVE_EXTERNAL=1",
        "E:ID_DRIVE_FLASH_CF=1",
        "E:ID_DRIVE_FLASH_MS=1",
        "E:ID_DRIVE_FLASH_SM=1",
        "E:ID_DRIVE_FLASH_XD=1",
    ] {
        if has(tag) {
            conflicts.push(tag.into());
        }
    }
    if combined.lines().any(|line| line.starts_with("E:ID_NVME")) {
        conflicts.push("ID_NVME".into());
    }
    let lower = model.to_ascii_lowercase();
    for token in [
        "ssd",
        "nvme",
        "sata",
        "hdd",
        "harddisk",
        "hard disk",
        "enclosure",
    ] {
        if lower.contains(token) {
            conflicts.push(format!("model contains {token}"));
        }
    }
    UsbStickEvidence {
        vendor_id: vendor_id.to_owned(),
        product_id: product_id.to_owned(),
        model: model.to_owned(),
        serial: serial.to_owned(),
        id_type_disk: property("E:ID_TYPE=") == "disk",
        usb_storage_driver: property("E:ID_USB_DRIVER=") == "usb-storage",
        mass_storage_interface: property("E:ID_USB_INTERFACES=").contains(":080650:"),
        thumb: has("E:ID_DRIVE_THUMB=1"),
        conflicts,
    }
}

fn classify_usb_stick(evidence: &UsbStickEvidence, reviewed: &[ReviewedUsbStick]) -> Result<()> {
    ensure!(
        !evidence.vendor_id.is_empty()
            && !evidence.product_id.is_empty()
            && !evidence.model.is_empty()
            && !evidence.serial.is_empty(),
        "incomplete USB flash-drive identity"
    );
    ensure!(
        evidence.conflicts.is_empty(),
        "conflicting USB storage classification: {}",
        evidence.conflicts.join(", ")
    );
    ensure!(
        evidence.id_type_disk && evidence.usb_storage_driver && evidence.mass_storage_interface,
        "not a direct USB mass-storage device"
    );
    ensure!(
        evidence
            .serial
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            && !evidence
                .serial
                .trim_start_matches("0x")
                .chars()
                .all(|c| c == '0'),
        "incomplete USB flash-drive serial identity"
    );
    ensure!(
        evidence.thumb,
        "missing corroborating USB thumb-drive descriptor"
    );
    let matched = reviewed.iter().any(|rule| {
        evidence.vendor_id.eq_ignore_ascii_case(rule.vendor_id)
            && evidence.product_id.eq_ignore_ascii_case(rule.product_id)
            && evidence.model.eq_ignore_ascii_case(rule.model)
            && evidence.serial.starts_with(rule.serial_prefix)
            && evidence.has_property(rule.required_property)
    });
    ensure!(
        matched,
        "no reviewed positive USB flash-drive hardware evidence"
    );
    Ok(())
}

fn classify_evidence(
    card: &Card,
    active: &BTreeSet<String>,
    reviewed: &[ReviewedUsbStick],
) -> Result<&'static str> {
    let path = &card.path;
    ensure!(
        path.starts_with("/sys/devices/")
            && ![
                "virtual/", "iscsi", "session", "fc_host", "nvme", "/ata", "/sas", "virtio",
                "/vmbus", "/xen", "/rport-", "nfs", "cifs", "ceph", "rbd", "nbd", "drbd", "zram",
                "loop"
            ]
            .iter()
            .any(|tag| path.contains(tag)),
        "non-local or virtual topology"
    );
    ensure!(
        card.removable && !card.read_only && card.capacity > 0 && card.seq > 0,
        "not writable removable media"
    );
    ensure!(
        !card.vendor.is_empty()
            && !card.model.is_empty()
            && !card.serial.is_empty()
            && card
                .serial
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            && !card
                .serial
                .trim_start_matches("0x")
                .chars()
                .all(|c| c == '0'),
        "incomplete device identity"
    );
    ensure!(!active.contains(&card.dev), "whole device mounted or swap");
    unused(&card.whole, active)?;
    for part in &card.children {
        unused(part, active)?;
    }
    match &card.medium {
        Medium::Sd(cid)
            if path.contains("/mmc_host/")
                && cid.len() == 32
                && cid.bytes().all(|b| b.is_ascii_hexdigit())
                && cid != &"0".repeat(32) =>
        {
            Ok("sd")
        }
        Medium::UsbSd
            if path.contains("/usb") && path.contains("/host") && path.contains("/target") =>
        {
            Ok("usb-sd-reader")
        }
        Medium::UsbStick if path.contains("/usb") => {
            let evidence = card
                .usb_stick
                .as_ref()
                .context("USB flash drive lacks positive evidence")?;
            classify_usb_stick(evidence, reviewed)?;
            Ok("usb-flash-drive")
        }
        _ => bail!("no positive SD media or supported SD reader identity"),
    }
}

fn eligible(card: &Card, active: &BTreeSet<String>) -> Result<()> {
    classify_evidence(card, active, REVIEWED_USB_STICKS).map(|_| ())
}

fn same(selected: &Card, current: Option<&Card>) -> Result<()> {
    ensure!(
        Some(selected) == current,
        "card removed or identity, capacity or topology changed"
    );
    Ok(())
}

fn attr(path: &Path, key: &str) -> Result<String> {
    Ok(fs::read_to_string(path.join(key))
        .with_context(|| format!("{}/{key}", path.display()))?
        .trim()
        .to_owned())
}

fn number(path: &Path, key: &str) -> Result<u64> {
    Ok(attr(path, key)?.parse()?)
}
fn devnum(n: u64) -> String {
    format!("{}:{}", libc::major(n), libc::minor(n))
}

fn protect(
    dev: &str,
    ids: &mut BTreeSet<String>,
    slaves: &impl Fn(&str) -> Result<Vec<String>>,
) -> Result<()> {
    if ids.insert(dev.to_owned()) {
        for backing in slaves(dev)? {
            protect(&backing, ids, slaves)?;
        }
    }
    Ok(())
}

fn backing(dev: &str) -> Result<Vec<String>> {
    let path = Path::new("/sys/dev/block").join(dev).canonicalize()?;
    if path.join("partition").try_exists()? {
        return Ok(vec![attr(
            path.parent().context("missing disk parent")?,
            "dev",
        )?]);
    }
    fs::read_dir(path.join("slaves"))?
        .map(|p| attr(&p?.path(), "dev"))
        .collect()
}

// Only direct, unambiguous desktop mounts of this particular SD card may
// be prepared. All other mounts still protect their entire backing chain.
fn mount_plan(
    card: &Card,
    inventory: &str,
    mut ids: BTreeSet<String>,
    slaves: &impl Fn(&str) -> Result<Vec<String>>,
) -> Result<Vec<Mount>> {
    let mut root = false;
    let mut mounts = Vec::new();
    let mut parents = BTreeSet::new();
    let mut points = BTreeSet::new();
    let mut covered = BTreeSet::new();
    for line in inventory.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        ensure!(fields.len() >= 10, "bad mount inventory");
        parents.insert(fields[1].parse::<u64>()?);
        if !points.insert(fields[4]) {
            covered.insert(fields[4]);
        }
        let critical = matches!(fields[4], "/" | "/boot" | "/boot/efi" | "/efi");
        root |= fields[4] == "/";
        if fields[2].starts_with("0:") {
            ensure!(
                !critical,
                "cannot establish host backing disk for {}",
                fields[4]
            );
        } else if let Some(node) = card
            .children
            .iter()
            .chain(card.children.is_empty().then_some(&card.whole))
            .find(|node| node.dev == fields[2])
        {
            let sep = fields
                .iter()
                .position(|f| *f == "-")
                .context("invalid mount record")?;
            ensure!(
                fields[3] == "/"
                    && (fields[4].starts_with("/media/") || fields[4].starts_with("/run/media/"))
                    && fields.get(sep + 2).and_then(|s| s.strip_prefix("/dev/"))
                        == Some(node.name.as_str())
                    && !mounts.iter().any(|m: &Mount| m.dev == node.dev),
                "protected or ambiguous mount on /dev/{}",
                node.name
            );
            mounts.push(Mount {
                id: fields[0].parse()?,
                dev: node.dev.clone(),
                path: fields[4].to_owned(),
            });
        } else {
            protect(fields[2], &mut ids, slaves)?;
        }
    }
    ensure!(root, "missing host root mount");
    eligible(card, &ids)?;
    for mount in &mut mounts {
        ensure!(
            !parents.contains(&mount.id) && !covered.contains(mount.path.as_str()),
            "nested or covered card mount"
        );
        // mountinfo escapes whitespace and literal backslashes in path fields.
        mount.path = mount
            .path
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\");
    }
    mounts.sort_by_key(|m| m.id);
    Ok(mounts)
}

fn active(card: &Card) -> Result<Vec<Mount>> {
    let mut ids = BTreeSet::new();
    let swaps = fs::read_to_string("/proc/swaps")?;
    ensure!(swaps.starts_with("Filename"), "unresolved swap inventory");
    for line in swaps.lines().skip(1) {
        let path = line.split_whitespace().next().context("unknown swap")?;
        let meta = fs::metadata(path).context("unresolved swap")?;
        protect(
            &devnum(if meta.file_type().is_block_device() {
                meta.rdev()
            } else {
                meta.dev()
            }),
            &mut ids,
            &backing,
        )?;
    }
    mount_plan(
        card,
        &fs::read_to_string("/proc/self/mountinfo")?,
        ids,
        &backing,
    )
}

fn unmount(mount: &Mount) -> Result<()> {
    let path = std::ffi::CString::new(mount.path.as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statx>::uninit();
    // SAFETY: path is NUL-terminated and stat points to writable statx storage.
    let result = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_MNT_ID,
            stat.as_mut_ptr(),
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: statx wrote the structure on success.
    let stat = unsafe { stat.assume_init() };
    ensure!(
        stat.stx_mask & libc::STATX_MNT_ID != 0
            && stat.stx_mnt_id == mount.id
            && format!("{}:{}", stat.stx_dev_major, stat.stx_dev_minor) == mount.dev,
        "card mount changed before unmount"
    );
    // SAFETY: the path remains live. Never force or lazily detach a busy mount.
    if unsafe { libc::umount2(path.as_ptr(), libc::UMOUNT_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error()).with_context(|| {
            format!(
                "cannot unmount {:?}; close files on the card and retry",
                mount.path
            )
        });
    }
    Ok(())
}

fn udev(dev: &str) -> Result<String> {
    let db = format!("/run/udev/data/b{dev}");
    match fs::read_to_string(db) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.into()),
    }
}

fn node(path: &Path, partition: bool) -> Result<Node> {
    let dev = attr(path, "dev")?;
    let info = udev(&dev)?;
    let mut busy = fs::read_dir(path.join("holders"))?.next().is_some();
    if !partition {
        busy |= fs::read_dir(path.join("slaves"))?.next().is_some();
    }
    busy |= info.lines().any(|l| {
        l == "E:DM_MULTIPATH_DEVICE_PATH=1"
            || l.starts_with("E:MD_UUID=")
            || l.starts_with("E:DM_UUID=")
    });
    let signature = info
        .lines()
        .find_map(|l| l.strip_prefix("E:ID_FS_TYPE="))
        .unwrap_or_default()
        .into();
    Ok(Node {
        name: path
            .file_name()
            .context("missing node name")?
            .to_string_lossy()
            .into_owned(),
        dev,
        start: if partition { number(path, "start")? } else { 0 },
        len: number(path, "size")?,
        busy,
        signature,
        children: vec![],
    })
}

fn property<'a>(info: &'a str, prefix: &str) -> Option<&'a str> {
    info.lines().find_map(|line| line.strip_prefix(prefix))
}

fn classify_reader(
    info: &str,
    parent: &str,
    serial: &str,
    slots: &[Slot],
    dev: &str,
) -> Result<()> {
    let has = |value: &str| info.lines().any(|line| line == value);
    for db in [info, parent] {
        ensure!(
            property(db, "E:ID_BUS=") == Some("usb")
                && property(db, "E:ID_SERIAL_SHORT=") == Some(serial),
            "USB parent and disk identity disagree"
        );
        ensure!(
            !db.lines().any(|line| matches!(
                line,
                "E:ID_ATA=1"
                    | "E:ID_DRIVE_EXTERNAL=1"
                    | "E:ID_DRIVE_THUMB=1"
                    | "E:ID_DRIVE_FLASH_CF=1"
                    | "E:ID_DRIVE_FLASH_MS=1"
                    | "E:ID_DRIVE_FLASH_SM=1"
                    | "E:ID_DRIVE_FLASH_XD=1"
                    | "E:ID_CDROM=1"
            ) || line.starts_with("E:ID_NVME")),
            "conflicting USB storage classification"
        );
    }
    for key in ["E:ID_VENDOR_ID=", "E:ID_MODEL_ID="] {
        ensure!(
            property(info, key) == property(parent, key),
            "USB identifiers disagree"
        );
    }
    // The USB database is optional. Require two independent indications:
    // explicit SD classification, a reader descriptor, or multiple removable
    // LUNs on the same mass-storage target. Never accept a model by itself.
    let mut card_reader = false;
    for model in [parent, info].into_iter().flat_map(|db| {
        ["E:ID_MODEL_FROM_DATABASE=", "E:ID_MODEL="]
            .into_iter()
            .filter_map(move |key| property(db, key))
    }) {
        let model = model.to_ascii_lowercase().replace([' ', '-', '_'], "");
        ensure!(
            !["ssd", "nvme", "sata", "harddisk", "enclosure"]
                .iter()
                .any(|s| model.contains(s)),
            "conflicting disk or enclosure identity"
        );
        card_reader |= model.contains("cardreader")
            || model.contains("sdreader")
            || model.contains("sdmmcreader");
    }
    let sd = has("E:ID_DRIVE_FLASH_SD=1");
    ensure!(
        has("E:ID_TYPE=disk")
            && has("E:ID_USB_DRIVER=usb-storage")
            && has("E:ID_USB_INTERFACES=:080650:")
            && (if slots.len() > 1 {
                sd || card_reader
            } else {
                sd && card_reader
            }),
        "no corroborated USB card-reader classification"
    );
    let mut luns = BTreeSet::new();
    let mut devices = BTreeSet::new();
    for slot in slots {
        ensure!(
            slot.removable && luns.insert(slot.lun) && devices.insert(&slot.dev),
            "fixed or ambiguous reader slot"
        );
    }
    let mut populated = slots.iter().filter(|s| s.sectors > 0);
    let selected = populated.next().context("empty reader")?;
    ensure!(
        populated.next().is_none() && selected.dev == dev,
        "empty or ambiguous reader slot"
    );
    ensure!(
        has(&format!("E:ID_INSTANCE=0:{}", selected.lun)),
        "reader LUN mismatch"
    );
    Ok(())
}

fn reader(info: &str, parent: &str, serial: &str, slots: &[Slot], dev: &str) -> Result<()> {
    classify_reader(info, parent, serial, slots, dev)
}

// Walk only the selected SCSI target. All logical units must be real,
// directly attached disks on the same USB mass-storage interface.
fn reader_slots(sys: &Path, usb: &Path) -> Result<Vec<Slot>> {
    let device = sys.join("device").canonicalize()?;
    let target = device.parent().context("missing SCSI target")?;
    let interface = target.ancestors().nth(2).context("missing USB interface")?;
    ensure!(
        interface.parent() == Some(usb)
            && interface
                .join("driver")
                .canonicalize()?
                .ends_with("usb-storage")
            && attr(interface, "bInterfaceClass")? == "08"
            && attr(interface, "bInterfaceSubClass")? == "06"
            && attr(interface, "bInterfaceProtocol")? == "50",
        "not a direct USB mass-storage reader"
    );
    let prefix = target
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("target"))
        .context("invalid SCSI target")?;
    let mut slots = Vec::new();
    for entry in fs::read_dir(target)? {
        let path = entry?.path();
        let Some((id, lun)) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.rsplit_once(':'))
        else {
            continue;
        };
        ensure!(
            id == prefix && attr(&path, "type")? == "0" && attr(&path, "state")? == "running",
            "inconsistent SCSI reader target"
        );
        let mut blocks = fs::read_dir(path.join("block"))?;
        let block = blocks.next().context("reader slot has no disk")??.path();
        ensure!(
            blocks.next().is_none() && block.join("device").canonicalize()? == path,
            "ambiguous reader slot topology"
        );
        slots.push(Slot {
            lun: lun.parse()?,
            dev: attr(&block, "dev")?,
            sectors: number(&block, "size")?,
            removable: attr(&block, "removable")? == "1",
        });
    }
    slots.sort_by_key(|s| s.lun);
    Ok(slots)
}

fn inspect(name: &str) -> Result<Card> {
    let sys = fs::canonicalize(Path::new("/sys/class/block").join(name))?;
    ensure!(
        !sys.join("partition").try_exists()? && sys.ends_with(format!("block/{name}")),
        "not a whole disk"
    );
    let whole = node(&sys, false)?;
    let seq = number(&sys, "diskseq")?;
    let path = sys.to_str().context("invalid sysfs path")?.to_owned();
    let mut slots = Vec::new();
    let mut usb_id = String::new();
    let mut usb_stick = None;
    let (medium, vendor, model, serial) = if path.contains("/mmc_host/")
        && attr(&sys, "device/type")? == "SD"
    {
        (
            Medium::Sd(attr(&sys, "device/cid")?),
            attr(&sys, "device/manfid")?,
            attr(&sys, "device/name")?,
            attr(&sys, "device/serial")?,
        )
    } else {
        let info = udev(&whole.dev)?;
        ensure!(
            path.contains("/usb") && attr(&sys, "device/type")? == "0",
            "USB transport alone cannot establish SD eligibility; unsupported or ambiguous reader"
        );
        let usb = sys
            .ancestors()
            .find(|p| p.join("idVendor").is_file() && p.join("idProduct").is_file())
            .context("no USB parent")?;
        let serial = attr(usb, "serial")?;
        let vendor_id = attr(usb, "idVendor")?;
        let product_id = attr(usb, "idProduct")?;
        let vendor = attr(usb, "manufacturer")?;
        let model = attr(&sys, "device/model")?;
        usb_id = format!("{vendor_id}:{product_id}");
        let parent = fs::read_to_string(format!("/run/udev/data/c{}", attr(usb, "dev")?))
            .context("missing USB parent identity")?;
        let reader_check: Result<Vec<Slot>> = (|| {
            let slots = reader_slots(&sys, usb)?;
            reader(&info, &parent, &serial, &slots, &whole.dev)?;
            ensure!(
                slots
                    .iter()
                    .any(|s| s.dev == whole.dev && s.sectors == whole.len),
                "reader media changed"
            );
            Ok(slots)
        })();
        match reader_check {
            Ok(reader_slots) => {
                slots = reader_slots;
                (Medium::UsbSd, vendor, model, serial)
            }
            Err(reader_error) => {
                let evidence =
                    usb_stick_evidence(&info, &parent, &serial, &model, &vendor_id, &product_id);
                classify_usb_stick(&evidence, REVIEWED_USB_STICKS).map_err(|stick_error| {
                    anyhow::anyhow!(
                        "no corroborated USB card-reader or reviewed flash-drive identity: {reader_error}; {stick_error}"
                    )
                })?;
                usb_stick = Some(evidence);
                (Medium::UsbStick, vendor, model, serial)
            }
        }
    };
    let mut children = Vec::new();
    for entry in fs::read_dir(&sys)? {
        let part = entry?.path();
        if part.is_dir() && part.join("partition").try_exists()? {
            let child = node(&part, true)?;
            ensure!(
                child.len > 0
                    && child.start > 0
                    && child
                        .start
                        .checked_add(child.len)
                        .is_some_and(|end| end <= whole.len),
                "invalid partition bounds"
            );
            children.push(child);
        }
    }
    children.sort_by_key(|n| n.start);
    let mut card = Card {
        table: String::new(),
        name: name.into(),
        dev: whole.dev.clone(),
        capacity: whole.len.checked_mul(512).context("capacity overflow")?,
        seq,
        path,
        vendor,
        model,
        serial,
        medium,
        slots,
        usb_id,
        removable: attr(&sys, "removable")? == "1",
        read_only: attr(&sys, "ro")? != "0",
        sector_size: u32::try_from(number(&sys, "queue/logical_block_size")?)
            .context("sector size overflow")?,
        usb_stick,
        whole,
        children,
        mounts: Vec::new(),
    };
    ensure!(
        card.sector_size == 512 && number(&sys, "diskseq")? == seq,
        "sector size or disk sequence changed"
    );
    card.mounts = active(&card)?;
    Ok(card)
}

fn unique(cards: &[Card]) -> Result<()> {
    let mut serials = BTreeSet::new();
    for card in cards {
        ensure!(
            serials.insert(&card.serial),
            "duplicate card or reader serial; cannot distinguish media"
        );
    }
    Ok(())
}

// For refusals, show only information already exported by the kernel and
// udev. Never open an excluded device to obtain a signature.
fn excluded(name: &str, sys: &Path, reason: &anyhow::Error) -> Vec<String> {
    let mut lines = vec![format!("Excluded /dev/{name}: {reason:#}")];
    let value = |key| attr(sys, key).unwrap_or_else(|_| "unknown".into());
    let (vendor, model, serial) = if sys.join("device/cid").is_file() {
        (
            value("device/manfid"),
            value("device/name"),
            value("device/serial"),
        )
    } else {
        let usb = sys.ancestors().find(|p| p.join("idVendor").is_file());
        let prop = |key| {
            usb.and_then(|p| attr(p, key).ok())
                .unwrap_or_else(|| "unknown".into())
        };
        (prop("manufacturer"), value("device/model"), prop("serial"))
    };
    lines.push(format!(
        "   manufacturer={vendor:?} model={model:?} serial={serial:?} sectors={:?} (512 bytes each)",
        value("size")
    ));
    if let Ok(entries) = fs::read_dir(sys) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.join("partition").is_file() {
                match node(&path, true) {
                    Ok(n) => lines.push(format!(
                        "   /dev/{} start={} sectors={} udev signature={:?}",
                        n.name, n.start, n.len, n.signature
                    )),
                    Err(_) => lines.push(format!(
                        "   {:?}: partition details unavailable",
                        entry.file_name()
                    )),
                }
            }
        }
    }
    lines
}

// Keep topology-checked candidates separate from probed write destinations.
fn candidates(verbose: bool, minimum_bytes: u64, log: &mut dyn FnMut(&str)) -> Result<Vec<Card>> {
    scan(verbose, minimum_bytes, log, None)
}

fn scan(
    verbose: bool,
    minimum_bytes: u64,
    log: &mut dyn FnMut(&str),
    required: Option<&str>,
) -> Result<Vec<Card>> {
    let mut cards = Vec::new();
    for entry in fs::read_dir("/sys/class/block")? {
        let entry = entry?;
        let path = entry.path().canonicalize()?;
        let s = path.to_string_lossy();
        if !(s.contains("/mmc_host/") || s.contains("/usb"))
            || path.join("partition").try_exists()?
        {
            continue;
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid kernel device name"))?;
        if !name.bytes().all(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        match inspect(&name) {
            Ok(card) => cards.push(card),
            Err(e) if required == Some(&name) => {
                return Err(e.context(format!("/dev/{name}: eligibility check failed")));
            }
            Err(e) if verbose => {
                for line in excluded(&name, &path, &e) {
                    log(&line);
                }
            }
            Err(_) => {}
        }
    }
    unique(&cards)?;
    cards.retain(|card| {
        let fits = card.capacity >= minimum_bytes;
        if !fits && verbose {
            log(&format!(
                "Excluded /dev/{}: too small for this image",
                card.name
            ));
        }
        fits
    });
    Ok(cards)
}

fn option_nonempty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn partition_index(name: &str, fallback: usize) -> u32 {
    let digits: String = name
        .chars()
        .rev()
        .take_while(|ch| ch.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    digits
        .parse::<u32>()
        .ok()
        .filter(|value| *value > 0)
        .unwrap_or(fallback as u32)
}

fn snapshot_from_card(
    card: &Card,
    generation: u64,
    eligibility: crate::media::Eligibility,
) -> crate::media::MediaSnapshot {
    use crate::media::{
        InstallationInfo, MediaIdentity, MediaKind, MediaSnapshot, MountRecord, MountState,
        PartitionSnapshot, ReaderIdentity,
    };
    let sector_size = if card.sector_size == 0 {
        512
    } else {
        card.sector_size
    };
    let kind = match card.medium {
        Medium::Sd(_) => MediaKind::SdCard,
        Medium::UsbSd => MediaKind::UsbCardReader,
        Medium::UsbStick => MediaKind::UsbFlashDrive,
        Medium::Unknown => MediaKind::Unknown,
    };
    let (usb_vendor_id, usb_product_id) = card
        .usb_id
        .split_once(':')
        .map_or((None, None), |(vendor, product)| {
            (option_nonempty(vendor), option_nonempty(product))
        });
    let reader = match card.medium {
        Medium::UsbSd => Some(ReaderIdentity {
            manufacturer: option_nonempty(&card.vendor),
            model: option_nonempty(&card.model),
            usb_vendor_id: usb_vendor_id.clone(),
            usb_product_id: usb_product_id.clone(),
            usb_identifier: option_nonempty(&card.usb_id),
            serial: option_nonempty(&card.serial),
            slot_count: u8::try_from(card.slots.len()).ok(),
        }),
        Medium::UsbStick => Some(ReaderIdentity {
            manufacturer: option_nonempty(&card.vendor),
            model: option_nonempty(&card.model),
            usb_vendor_id,
            usb_product_id,
            usb_identifier: option_nonempty(&card.usb_id),
            serial: None,
            slot_count: None,
        }),
        Medium::Sd(_) | Medium::Unknown => None,
    };
    let identity = MediaIdentity {
        serial: match card.medium {
            Medium::UsbSd => None,
            _ => option_nonempty(&card.serial),
        },
        cid: match &card.medium {
            Medium::Sd(cid) => option_nonempty(cid),
            _ => None,
        },
        disk_sequence: (card.seq > 0).then_some(card.seq),
    };
    let mut mounts = Vec::new();
    for mount in &card.mounts {
        let device_name =
            if let Some(node) = card.children.iter().find(|node| node.dev == mount.dev) {
                node.name.clone()
            } else if card.whole.dev == mount.dev {
                card.whole.name.clone()
            } else {
                mount.dev.clone()
            };
        let file_system = card
            .children
            .iter()
            .find(|node| node.dev == mount.dev)
            .and_then(|node| option_nonempty(&node.signature));
        mounts.push(MountRecord {
            device_path: format!("/dev/{device_name}"),
            mount_point: mount.path.clone(),
            mount_id: Some(mount.id),
            file_system,
            read_only: None,
        });
    }
    let mount_state =
        MountState::from_points(card.mounts.iter().map(|mount| mount.path.clone()).collect());
    let partitions = card
        .children
        .iter()
        .enumerate()
        .map(|(index, node)| {
            let part_mounts = card
                .mounts
                .iter()
                .filter(|mount| mount.dev == node.dev)
                .map(|mount| mount.path.clone())
                .collect();
            PartitionSnapshot {
                device_path: format!("/dev/{}", node.name),
                index: Some(partition_index(&node.name, index + 1)),
                start_lba: node.start,
                sector_count: node.len,
                sector_size_bytes: sector_size,
                start_bytes: node.start.saturating_mul(u64::from(sector_size)),
                size_bytes: node.len.saturating_mul(u64::from(sector_size)),
                filesystem: option_nonempty(&node.signature),
                label: None,
                mount_state: MountState::from_points(part_mounts),
                read_only: None,
            }
        })
        .collect();
    let transport = card.transport();
    MediaSnapshot {
        name: card.name.clone(),
        path: card.device_path(),
        backend: crate::media::BackendIdentity::new(format!("linux:{}:{}", card.name, card.seq)),
        generation,
        kind,
        vendor: option_nonempty(&card.vendor),
        model: option_nonempty(&card.model),
        transport: (transport != "unknown").then(|| transport.to_owned()),
        capacity_bytes: (card.capacity > 0).then_some(card.capacity),
        logical_sector_size_bytes: (sector_size > 0).then_some(sector_size),
        read_only: Some(card.read_only),
        identity,
        reader,
        mount_state,
        mounts,
        partition_table: option_nonempty(&card.table),
        partitions,
        installation: InstallationInfo {
            operating_system: None,
            version: None,
            architecture: None,
            platform: None,
            partition_table: option_nonempty(&card.table),
        },
        eligibility,
    }
}

struct PassiveInventory {
    devices: Vec<crate::Device>,
    snapshots: Vec<crate::media::MediaSnapshot>,
    notices: Vec<crate::media::MediaNotice>,
    notes: Vec<String>,
}

// Passive inventory never calls an authorization callback, never unmounts and
// never opens excluded hardware. Optional raw validation failing with EACCES
// still yields one provisional metadata snapshot with a single retained notice.
fn passive_inventory(
    cards: Vec<Card>,
    mut probe: impl FnMut(&mut Card) -> Result<()>,
) -> PassiveInventory {
    use crate::media::{BackendOperation, Eligibility, MediaNotice};
    const GENERATION: u64 = 1;
    let mut result = PassiveInventory {
        devices: Vec::new(),
        snapshots: Vec::new(),
        notices: Vec::new(),
        notes: Vec::new(),
    };
    for mut card in cards {
        let path = card.device_path();
        let before = card.clone();
        let (card, eligibility, notice) = match probe(&mut card) {
            Ok(()) => (
                card,
                Eligibility::Provisional {
                    missing: Vec::new(),
                },
                None,
            ),
            Err(error) if permission_denied(&error) => {
                let reason =
                    "raw access denied; authorize an explicit operation for details".to_owned();
                let notice = MediaNotice {
                    device_path: Some(path.clone()),
                    operation: BackendOperation::Details,
                    generation: GENERATION,
                    message: reason.clone(),
                };
                (
                    before,
                    Eligibility::Provisional {
                        missing: vec![reason],
                    },
                    Some(notice),
                )
            }
            Err(error) => {
                result.notes.push(format!("{path}: {error:#}"));
                continue;
            }
        };
        let snapshot = snapshot_from_card(&card, GENERATION, eligibility);
        let device = crate::Device::from_media_snapshot(&snapshot);
        result.devices.push(device);
        result.snapshots.push(snapshot);
        if let Some(notice) = notice {
            result.notices.push(notice);
        }
    }
    result
}

pub(crate) fn media_inventory_live(
    minimum: u64,
) -> Result<(
    Vec<crate::media::MediaSnapshot>,
    Vec<crate::media::MediaNotice>,
    Vec<String>,
)> {
    let cards = candidates(false, minimum, &mut |_| {})?;
    let result = passive_inventory(cards, Card::probe);
    Ok((result.snapshots, result.notices, result.notes))
}

/// Discover eligible devices passively without prompting or unmounting.
/// Diagnostics are sent to `log` when verbose.
pub(crate) fn discover(
    verbose: bool,
    minimum_bytes: u64,
    log: &mut dyn FnMut(&str),
) -> Result<Vec<crate::media::MediaSnapshot>> {
    let cards = candidates(verbose, minimum_bytes, log)?;
    let result = passive_inventory(cards, Card::probe);
    if verbose {
        for notice in &result.notices {
            if let Some(path) = &notice.device_path {
                log(&format!("Provisional {path}: {}", notice.message));
            }
        }
        for note in &result.notes {
            log(note);
        }
    }
    Ok(result.snapshots)
}

fn permission_denied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
}

/// Return passive metadata destinations. Discovery never prompts or elevates.
pub(crate) fn inventory(
    minimum: u64,
    _authorize: impl FnMut(&str, &str) -> Result<String>,
) -> Result<(Vec<crate::Device>, Vec<String>)> {
    let cards = candidates(false, minimum, &mut |_| {})?;
    let result = passive_inventory(cards, Card::probe);
    Ok((result.devices, result.notes))
}

#[allow(dead_code)]
fn probe_inventory(
    cards: Vec<Card>,
    mut probe: impl FnMut(&mut Card) -> Result<()>,
    mut inspect_card: impl FnMut(&str) -> Result<Card>,
    mut authorize: impl FnMut(&str, &str) -> Result<String>,
) -> (Vec<crate::Device>, Vec<String>) {
    let mut devices = Vec::new();
    let mut notes = Vec::new();
    for mut card in cards {
        let path = card.device_path();
        let before = card.clone();
        let result = match probe(&mut card) {
            // A successful read does not grant exclusive write access or
            // BLKFLSBUF. Keep those operations in the authorized helper.
            // SAFETY: geteuid has no arguments and no memory side effects.
            Ok(()) if unsafe { libc::geteuid() } != 0 => {
                fingerprint(&card).and_then(|token| authorized_device(card, token))
            }
            Ok(()) => Ok(crate::Device::from(card)),
            Err(error) if permission_denied(&error) => fingerprint(&before)
                .and_then(|key| authorize(&path, &key))
                .and_then(|token| {
                    same(&before, Some(&inspect_card(&before.name)?))?;
                    authorized_device(before, token)
                }),
            Err(error) => Err(error),
        };
        match result {
            Ok(device) => devices.push(device),
            Err(error) => notes.push(format!("{path}: {error:#}")),
        }
    }
    (devices, notes)
}

fn authorized_device(card: Card, token: String) -> Result<crate::Device> {
    ensure!(
        token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid card probe response"
    );
    let session = format!("{}:{}:{token}", card.name, card.seq);
    let mut device = crate::Device::from(card);
    // The local metadata alone never qualifies as a live write handle.
    device.card = None;
    device.authorized_identity = Some(session);
    Ok(device)
}

fn fingerprint(card: &Card) -> Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(card)?)))
}

/// Read-only probe of a topology-checked candidate, bound to its full inventory.
pub fn probe_identified_card(key: &str) -> Result<String> {
    for mut card in candidates(false, 0, &mut |_| {})? {
        if fingerprint(&card)? == key {
            card.probe()?;
            return fingerprint(&card);
        }
    }
    bail!("card changed before probe")
}

/// Re-probe from scratch; no caller-supplied path is ever opened.
pub fn revalidate_identity(token: &str) -> Result<crate::Device> {
    let name = token.split_once(':').context("missing card identity")?.0;
    let cards = scan(false, 0, &mut |_| {}, Some(name))?;
    recheck(cards, token, Card::probe)
}

fn recheck(
    cards: Vec<Card>,
    token: &str,
    probe: impl FnOnce(&mut Card) -> Result<()>,
) -> Result<crate::Device> {
    let (name, rest) = token.split_once(':').context("missing card identity")?;
    let (seq, expected) = rest.split_once(':').context("missing card fingerprint")?;
    let mut card = cards
        .into_iter()
        .find(|c| c.name == name)
        .context("selected card is no longer available")?;
    ensure!(
        card.seq == seq.parse::<u64>()?,
        "/dev/{name}: media changed (disk sequence {seq} -> {})",
        card.seq
    );
    probe(&mut card).with_context(|| format!("/dev/{name}: read-only recheck failed"))?;
    ensure!(
        fingerprint(&card)? == expected,
        "/dev/{name}: card identity, partition signatures or mounts changed"
    );
    Ok(card.into())
}

// The helper accepts an identity, never an arbitrary device or mount path.
// Disk sequences distinguish media changes; mount IDs bind the mount plan.
fn identity(card: &Card) -> String {
    let mut key = format!("{}:{}:{}", card.name, card.seq, card.capacity);
    for mount in &card.mounts {
        key.push_str(&format!(":{}", mount.id));
    }
    key
}

fn refresh_target<'a>(
    cards: &'a [Card],
    selected: Option<(&str, u64)>,
) -> Result<Option<&'a Card>> {
    if let Some((name, seq)) = selected {
        return cards
            .iter()
            .find(|c| c.name == name && c.seq == seq)
            .map(Some)
            .context("selected card removed or replaced; select again");
    }
    match cards {
        [only] => Ok(Some(only)),
        _ if cards.iter().all(|c| c.mounts.is_empty()) => Ok(None),
        _ => bail!("multiple SD cards: select one before refreshing"),
    }
}

fn detach_card(mut card: Card) -> Result<(String, String)> {
    card.probe()?;
    let mut refresh = || {
        let mut current = inspect(&card.name)?;
        current.probe()?;
        Ok(current)
    };
    let expected = card.prepare(&mut refresh, unmount)?;
    let mut current = inspect(&card.name)?;
    let key = fingerprint(&current)?;
    current.probe()?;
    same(&expected, Some(&current))?;
    Ok((key, fingerprint(&current)?))
}

/// Re-discover the exact card after authorization. Never open it for writing.
pub fn unmount_identified_card(key: &str) -> Result<(String, String)> {
    let card = candidates(false, 0, &mut |_| {})?
        .into_iter()
        .find(|c| !c.mounts.is_empty() && identity(c) == key)
        .context("card or mounts changed during authorization")?;
    detach_card(card)
}

/// Authorize one explicitly selected card through an interactive helper and
/// return a snapshot carrying the scoped authorized identity.
pub fn authorize_selected_card(
    name: &str,
    seq: u64,
    minimum: u64,
    authorize: impl FnOnce(&str, &str) -> Result<String>,
) -> Result<crate::Device> {
    let cards = candidates(false, minimum, &mut |_| {})?;
    let card = cards
        .into_iter()
        .find(|card| card.name == name && card.seq == seq)
        .context("selected card removed or replaced before authorization")?;
    let key = fingerprint(&card)?;
    let path = card.device_path();
    let token = authorize(&path, &key)?;
    let current = inspect(name)?;
    same(&card, Some(&current))?;
    authorized_device(current, token)
}

/// Explicit interactive refresh only. Returns the path of a prepared card.
pub fn prepare_refresh(
    minimum: u64,
    selected: Option<(&str, u64)>,
    authorize: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<Option<String>> {
    let cards = candidates(false, minimum, &mut |_| {})?;
    let Some(card) = refresh_target(&cards, selected)?.filter(|c| !c.mounts.is_empty()) else {
        return Ok(None);
    };
    let path = card.device_path();
    if let Err(error) = detach_card(card.clone()) {
        if !permission_denied(&error) {
            return Err(error.context(format!("{path}: preparation failed")));
        }
        authorize(&path, &identity(card))?;
    }
    let current = inspect(&card.name)?;
    let mut expected = card.clone();
    expected.mounts.clear();
    same(&expected, Some(&current))?;
    Ok(Some(path))
}

#[allow(dead_code)]
pub(crate) fn destination<'a>(input: &str, cards: &'a [Card]) -> Result<Option<&'a Card>> {
    if matches!(input, "" | "\n") {
        return Ok(None);
    }
    let path = input
        .strip_suffix('\n')
        .context("incomplete device path; cancelled")?;
    let mut matches = cards
        .iter()
        .filter(|card| path.strip_prefix("/dev/") == Some(card.name.as_str()));
    let card = matches
        .next()
        .context("device path does not match an eligible card; cancelled")?;
    ensure!(matches.next().is_none(), "ambiguous device path; cancelled");
    Ok(Some(card))
}

impl Card {
    /// Eligible card summary used by CLI, TUI and tests.
    pub fn summary(&self) -> String {
        let model = match self.model.as_str() {
            "MassStorageClass" => "Mass Storage Class",
            other => other,
        };
        let label = format!("{} {model}", self.vendor)
            .replace(|ch: char| ch == '_' || ch.is_control(), " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let mut size = self.capacity as f64;
        let mut unit = "B";
        for next in ["KB", "MB", "GB", "TB", "PB", "EB"] {
            if size < 1000.0 {
                break;
            }
            size /= 1000.0;
            unit = next;
        }
        format!("/dev/{}  {label}  {size:.2} {unit}", self.name)
    }

    /// Detailed diagnostics lines for verbose display.
    pub fn details(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for mount in &self.mounts {
            lines.push(format!(
                "   Will unmount {:?} after confirmation",
                mount.path
            ));
        }
        lines.push(format!(
            "   serial={} · {} bytes · {:?} removable · diskseq {} · {}",
            self.serial, self.capacity, self.medium, self.seq, self.dev
        ));
        lines.push(format!(
            "   {} · table {:?} · whole-disk signature {:?}",
            self.path, self.table, self.whole.signature
        ));
        if let Some(slot) = self.slots.iter().find(|s| s.dev == self.dev) {
            lines.push(format!(
                "   USB {} · LUN {} · {} slots",
                self.usb_id,
                slot.lun,
                self.slots.len()
            ));
        }
        for n in &self.children {
            lines.push(format!(
                "   /dev/{}  {}  LBA {}..{}  {:?}",
                n.name,
                n.dev,
                n.start,
                n.start + n.len - 1,
                n.signature
            ));
        }
        if self.children.is_empty() {
            lines.push("   No kernel partitions".into());
        }
        lines
    }

    /// Capacity in bytes.
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Device path such as `/dev/sdc`.
    pub fn device_path(&self) -> String {
        format!("/dev/{}", self.name)
    }

    /// Manufacturer string as reported by sysfs/udev.
    pub fn vendor(&self) -> &str {
        &self.vendor
    }

    /// Model string as reported by sysfs/udev.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Mounted partition paths that will be unmounted after confirmation.
    pub fn mount_paths(&self) -> Vec<String> {
        self.mounts.iter().map(|mount| mount.path.clone()).collect()
    }

    /// Kernel partition summaries.
    pub fn partition_summaries(&self) -> Vec<(String, u64, u64, String)> {
        self.children
            .iter()
            .map(|n| {
                (
                    format!("/dev/{}", n.name),
                    n.start,
                    n.len,
                    n.signature.clone(),
                )
            })
            .collect()
    }

    /// Transport description.
    pub fn transport(&self) -> &'static str {
        match self.medium {
            Medium::Sd(_) => "SD/MMC",
            Medium::UsbSd => "USB card reader",
            Medium::UsbStick => "USB flash drive",
            Medium::Unknown => "unknown",
        }
    }

    fn open(&self, write: bool) -> Result<File> {
        ensure!(!write || self.mounts.is_empty(), "card still mounted");
        // A mounted card can only be probed read-only. Exclusive access is
        // mandatory for every write, including after automatic unmount.
        let exclusive = if self.mounts.is_empty() {
            libc::O_EXCL
        } else {
            0
        };
        let file = OpenOptions::new()
            .read(true)
            .write(write)
            .custom_flags(libc::O_NOFOLLOW | exclusive | libc::O_CLOEXEC)
            .open(format!("/dev/{}", self.name))
            .context(if exclusive != 0 {
                "exclusive access unavailable"
            } else {
                "read-only probe unavailable"
            })?;
        let meta = file.metadata()?;
        ensure!(
            meta.file_type().is_block_device() && devnum(meta.rdev()) == self.dev,
            "wrong device node"
        );
        self.check(&file)?;
        Ok(file)
    }

    pub fn check(&self, file: &File) -> Result<()> {
        ensure!(
            query(file, 0x80081280)? == self.seq && query(file, 0x80081272)? == self.capacity,
            "card removed or replaced"
        );
        Ok(())
    }

    fn probe(&mut self) -> Result<()> {
        let file = self.open(false)?;
        self.signatures(&file)
    }

    fn signatures(&mut self, file: &File) -> Result<()> {
        self.table = partitions(file, &self.children)?;
        for node in std::iter::once(&mut self.whole).chain(&mut self.children) {
            let found = signature(file, node.start, node.len)?;
            if !found.is_empty() {
                node.signature = found;
            }
        }
        self.check(file)?;
        ensure!(active(self)? == self.mounts, "card mounts changed");
        Ok(())
    }

    fn prepare(
        &self,
        mut refresh: impl FnMut() -> Result<Card>,
        mut detach: impl FnMut(&Mount) -> Result<()>,
    ) -> Result<Card> {
        let mut expected = self.clone();
        while let Some(mount) = expected.mounts.last() {
            same(&expected, Some(&refresh()?))?;
            detach(mount)?;
            expected.mounts.pop();
        }
        Ok(expected)
    }

    pub fn exclusive(&self) -> Result<File> {
        self.exclusive_with(&mut |_| {})
    }

    /// Unmount eligible desktop mounts, then revalidate and open exclusively.
    pub fn exclusive_with(&self, on_unmount: &mut dyn FnMut(&str)) -> Result<File> {
        let ready = self.prepare(
            || {
                let mut current = inspect(&self.name)?;
                current.probe()?;
                Ok(current)
            },
            |mount| {
                on_unmount(&mount.path);
                unmount(mount)
            },
        )?;
        let file = ready.open(true)?;
        let mut current = inspect(&self.name)?;
        current.signatures(&file)?;
        same(&ready, Some(&current))?;
        self.check(&file)?;
        Ok(file)
    }
}

fn query(file: &File, request: libc::c_ulong) -> Result<u64> {
    let mut value = 0u64;
    // SAFETY: BLKGETDISKSEQ and BLKGETSIZE64 each write one u64 to a live buffer.
    if unsafe { libc::ioctl(file.as_raw_fd(), request, &mut value) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(value)
}
pub(super) fn sync_batch(file: &File) -> Result<()> {
    // fdatasync makes the submitted batch durable without the final cache
    // invalidation, which is only needed once the whole write stage is done.
    file.sync_data()?;
    Ok(())
}

pub(super) fn flush(file: &File) -> Result<()> {
    file.sync_all()?;
    // SAFETY: BLKFLSBUF takes no pointer; invalidate cached reads on this exclusive fd.
    if unsafe { libc::ioctl(file.as_raw_fd(), 0x1261) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

type Probe = *mut libc::c_void;
#[link(name = "blkid")]
unsafe extern "C" {
    fn blkid_new_probe() -> Probe;
    fn blkid_free_probe(p: Probe);
    fn blkid_probe_set_device(p: Probe, fd: libc::c_int, off: i64, len: i64) -> libc::c_int;
    fn blkid_do_safeprobe(p: Probe) -> libc::c_int;
    fn blkid_probe_get_partitions(p: Probe) -> Probe;
    fn blkid_partlist_numof_partitions(list: Probe) -> i32;
    fn blkid_partlist_get_table(list: Probe) -> Probe;
    fn blkid_parttable_get_type(table: Probe) -> *const libc::c_char;
    fn blkid_partlist_get_partition(list: Probe, n: i32) -> Probe;
    fn blkid_partition_get_start(part: Probe) -> i64;
    fn blkid_partition_get_size(part: Probe) -> i64;
    fn blkid_probe_lookup_value(
        p: Probe,
        key: *const libc::c_char,
        out: *mut *const libc::c_char,
        len: *mut usize,
    ) -> libc::c_int;
}

fn partitions(file: &File, children: &[Node]) -> Result<String> {
    // SAFETY: all list/table/entry pointers are borrowed from the probe while
    // its fd is live. Check each pointer before use and copy out only strings.
    unsafe {
        let probe = blkid_new_probe();
        ensure!(!probe.is_null(), "no partition probe");
        let result = (|| -> Result<String> {
            ensure!(
                blkid_probe_set_device(probe, file.as_raw_fd(), 0, 0) == 0,
                "partition probe failed"
            );
            let list = blkid_probe_get_partitions(probe);
            ensure!(!list.is_null(), "unreadable partition list");
            let count = blkid_partlist_numof_partitions(list);
            ensure!(
                usize::try_from(count)? == children.len(),
                "kernel and disk partition counts differ"
            );
            let table = blkid_partlist_get_table(list);
            if table.is_null() {
                ensure!(count == 0, "missing partition table");
                return Ok("none".into());
            }
            let ty = blkid_parttable_get_type(table);
            ensure!(!ty.is_null(), "unknown partition table");
            let ty = std::ffi::CStr::from_ptr(ty).to_str()?;
            // Compare the disk geometry with the kernel's devices. Boot flags,
            // partition types and previous filesystems don't establish host use.
            let mut ranges = Vec::new();
            for i in 0..count {
                let part = blkid_partlist_get_partition(list, i);
                ensure!(!part.is_null(), "missing partition");
                ranges.push((
                    u64::try_from(blkid_partition_get_start(part))?,
                    u64::try_from(blkid_partition_get_size(part))?,
                ));
            }
            ranges.sort_unstable();
            ensure!(
                ranges
                    .iter()
                    .copied()
                    .eq(children.iter().map(|n| (n.start, n.len)))
                    && children
                        .windows(2)
                        .all(|pair| pair[0].start + pair[0].len <= pair[1].start),
                "ambiguous partition boundaries"
            );
            Ok(ty.to_owned())
        })();
        blkid_free_probe(probe);
        result
    }
}

fn signature(file: &File, start: u64, sectors: u64) -> Result<String> {
    let off = i64::try_from(start)?
        .checked_mul(512)
        .context("offset overflow")?;
    let len = i64::try_from(sectors)?
        .checked_mul(512)
        .context("length overflow")?;
    // SAFETY: libblkid borrows the live fd; copy its NUL-terminated TYPE before
    // freeing the probe. No pointer outlives the allocation.
    unsafe {
        let p = blkid_new_probe();
        ensure!(!p.is_null(), "cannot allocate signature probe");
        let mut value = std::ptr::null();
        let result = if blkid_probe_set_device(p, file.as_raw_fd(), off, len) != 0 {
            Err(anyhow::anyhow!("cannot inspect media"))
        } else {
            match blkid_do_safeprobe(p) {
                1 => Ok(String::new()),
                0 if blkid_probe_lookup_value(
                    p,
                    c"TYPE".as_ptr(),
                    &mut value,
                    std::ptr::null_mut(),
                ) == 0
                    && !value.is_null() =>
                {
                    Ok(std::ffi::CStr::from_ptr(value)
                        .to_string_lossy()
                        .into_owned())
                }
                0 => Ok(String::new()),
                -2 => Ok("multiple signatures".into()),
                _ => Err(anyhow::anyhow!("unreadable storage signature")),
            }
        };
        blkid_free_probe(p);
        result
    }
}
#[cfg(test)]
#[path = "linux_ut.rs"]
mod tests;
