use super::*;
use zbus::zvariant::{Str, Value};

fn snapshot() -> ManagedObjects {
    snapshot_with_labels("", &[""])
}

fn snapshot_with_labels(disk: &str, partitions: &[&str]) -> ManagedObjects {
    let mut objects = ManagedObjects::new();
    objects
        .entry("/drive".try_into().unwrap())
        .or_default()
        .insert(
            DRIVE.try_into().unwrap(),
            Properties::from([
                ("Removable".into(), true.into()),
                ("Model".into(), Str::from("Flash").into()),
            ]),
        );
    for (index, label) in std::iter::once(disk)
        .chain(partitions.iter().copied())
        .enumerate()
    {
        let name = if index == 0 {
            "sdb".to_owned()
        } else {
            format!("sdb{index}")
        };
        let path = format!("/{name}").try_into().unwrap();
        let interfaces = objects.entry(path).or_default();
        let bytes = format!("/dev/{name}\0").into_bytes();
        interfaces.insert(
            BLOCK.try_into().unwrap(),
            Properties::from([
                (
                    "Device".into(),
                    OwnedValue::try_from(Value::from(bytes)).unwrap(),
                ),
                (
                    "Drive".into(),
                    ObjectPath::try_from("/drive").unwrap().into(),
                ),
                ("HintSystem".into(), false.into()),
                ("ReadOnly".into(), false.into()),
                ("HintIgnore".into(), false.into()),
                ("Size".into(), 4096u64.into()),
                ("IdLabel".into(), Str::from(label).into()),
            ]),
        );
        if index != 0 {
            interfaces.insert(PARTITION.try_into().unwrap(), Properties::new());
        }
    }
    objects
}

fn listed_device(objects: &ManagedObjects, partitions: &[&str]) -> Device {
    let mut devices = collect_for_listing(objects, |_| {
        Ok(sysfs::Status {
            removable: true,
            partitions: partitions.iter().map(|name| name.to_string()).collect(),
            ..Default::default()
        })
    })
    .unwrap();
    assert_eq!(devices.len(), 1);
    devices.pop().unwrap()
}

#[test]
fn lists_sole_nonblank_partition_label() {
    let objects = snapshot_with_labels("", &["BACKUP"]);
    assert_eq!(listed_device(&objects, &["sdb1"]).label, "BACKUP");
    for disk in ["", " \t"] {
        let objects = snapshot_with_labels(disk, &["BACKUP", "  "]);
        let device = listed_device(&objects, &["sdb1", "sdb2"]);
        assert_eq!(device.label, "BACKUP");
        assert_eq!(device.refusal(), None);
    }
}

#[test]
fn acquisition_keeps_disk_label_policy() {
    let objects = snapshot_with_labels("", &["BACKUP"]);
    let devices = collect(&objects, |_| {
        Ok(sysfs::Status {
            partitions: vec!["sdb1".into()],
            ..Default::default()
        })
    })
    .unwrap();
    assert_eq!(devices[0].label, "Flash");
}

#[test]
fn disk_label_takes_precedence() {
    let objects = snapshot_with_labels("DISK", &["BACKUP"]);
    assert_eq!(listed_device(&objects, &["sdb1"]).label, "DISK");
}

#[test]
fn missing_partition_label_uses_model() {
    let mut objects = snapshot_with_labels("", &["BACKUP", ""]);
    let block = objects
        .get_mut(&ObjectPath::try_from("/sdb2").unwrap())
        .unwrap()
        .get_mut(BLOCK)
        .unwrap();
    block.remove("IdLabel");
    assert_eq!(listed_device(&objects, &["sdb1", "sdb2"]).label, "Flash");
}

#[test]
fn wrong_type_partition_label_uses_model() {
    let mut objects = snapshot_with_labels("", &["BACKUP", ""]);
    let block = objects
        .get_mut(&ObjectPath::try_from("/sdb2").unwrap())
        .unwrap()
        .get_mut(BLOCK)
        .unwrap();
    block.insert("IdLabel".into(), true.into());
    assert_eq!(listed_device(&objects, &["sdb1", "sdb2"]).label, "Flash");
}

#[test]
fn ambiguous_partition_labels_use_model() {
    for second in ["BACKUP", "OTHER"] {
        let objects = snapshot_with_labels("", &["BACKUP", second]);
        assert_eq!(listed_device(&objects, &["sdb1", "sdb2"]).label, "Flash");
    }
}

#[test]
fn mismatched_membership_refuses_and_uses_model() {
    let objects = snapshot_with_labels("", &["BACKUP", ""]);
    for partitions in [&["sdb1"][..], &["sdb1", "sdb2", "sdb3"]] {
        let device = listed_device(&objects, partitions);
        assert_eq!(device.unavailable, Some(AccessError::Inconsistent));
        assert_eq!(device.label, "Flash");
    }
    let mut objects = snapshot_with_labels("", &["BACKUP"]);
    objects
        .get_mut(&ObjectPath::try_from("/sdb1").unwrap())
        .unwrap()
        .get_mut(BLOCK)
        .unwrap()
        .insert(
            "Drive".into(),
            ObjectPath::try_from("/other").unwrap().into(),
        );
    let device = listed_device(&objects, &["sdb1"]);
    assert_eq!(device.unavailable, Some(AccessError::Inconsistent));
    assert_eq!(device.label, "Flash");
}

#[test]
fn combines_drive_and_partition_state() {
    let mut objects = snapshot();
    let inspect = |name: &str| {
        assert_eq!(name, "sdb");
        Ok(sysfs::Status {
            removable: true,
            partitions: vec!["sdb1".into()],
            ..Default::default()
        })
    };
    let devices = collect(&objects, inspect).unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].label, "Flash");
    assert_eq!(devices[0].refusal(), None);

    let missing = collect(&objects, |_| Ok(sysfs::Status::default())).unwrap();
    assert_eq!(missing[0].unavailable, Some(AccessError::Inconsistent));

    let partition = ObjectPath::try_from("/sdb1").unwrap();
    for (hint, reason) in [
        ("ReadOnly", AccessError::ReadOnly),
        ("HintIgnore", AccessError::Ignored),
    ] {
        let mut changed = snapshot();
        let part = changed.get_mut(&partition).unwrap();
        part.get_mut(BLOCK)
            .unwrap()
            .insert(hint.into(), true.into());
        assert_eq!(
            collect(&changed, inspect).unwrap()[0].unavailable,
            Some(reason)
        );
    }
    let part = objects.get_mut(&partition).unwrap();
    part.insert(
        SWAP.try_into().unwrap(),
        Properties::from([("Active".into(), true.into())]),
    );
    assert_eq!(
        collect(&objects, inspect).unwrap()[0].unavailable,
        Some(AccessError::InUse)
    );
    let part = objects.get_mut(&partition).unwrap();
    let mounts = Value::from(vec![b"/media/test\0".to_vec()]);
    part.insert(
        FILESYSTEM.try_into().unwrap(),
        Properties::from([("MountPoints".into(), OwnedValue::try_from(mounts).unwrap())]),
    );
    assert!(collect(&objects, inspect).unwrap()[0].mounted);
    objects.remove(&partition);
    assert_eq!(
        collect(&objects, inspect).unwrap()[0].unavailable,
        Some(AccessError::Inconsistent)
    );
    objects.remove(&ObjectPath::try_from("/drive").unwrap());
    assert!(collect(&objects, inspect).is_err());
}
