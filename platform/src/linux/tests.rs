use super::*;
use zbus::zvariant::{Str, Value};

fn snapshot() -> ManagedObjects {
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
    for name in ["sdb", "sdb1"] {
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
                ("IdLabel".into(), Str::from("").into()),
            ]),
        );
        if name == "sdb1" {
            interfaces.insert(PARTITION.try_into().unwrap(), Properties::new());
        }
    }
    objects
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
