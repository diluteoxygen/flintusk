use flintusk_core::{AccessError, Device, Refusal};

fn removable_drive() -> Device {
    Device {
        id: "usb-1".into(),
        label: "BACKUP".into(),
        size_bytes: 8_u64 << 30,
        system: false,
        mounted: false,
        unavailable: None,
        removable: true,
    }
}

#[test]
fn allows_unmounted_removable_drive() {
    assert!(removable_drive().refusal().is_none());
}

#[test]
fn preserves_each_access_error_until_it_is_cleared() {
    let mut drive = removable_drive();
    for reason in [
        AccessError::InUse,
        AccessError::ReadOnly,
        AccessError::Ignored,
        AccessError::Inconsistent,
    ] {
        drive.unavailable = Some(reason);
        assert_eq!(drive.refusal(), Some(Refusal::Unavailable(reason)));

        drive.unavailable = None;
        assert_eq!(drive.refusal(), None);
    }
}

#[test]
fn each_unsafe_condition_is_sufficient_to_refuse_a_drive() {
    let mut drive = removable_drive();

    drive.system = true;
    assert_eq!(drive.refusal(), Some(Refusal::System));
    drive.system = false;
    assert_eq!(drive.refusal(), None);

    drive.mounted = true;
    assert_eq!(drive.refusal(), Some(Refusal::Mounted));
    drive.mounted = false;
    assert_eq!(drive.refusal(), None);

    drive.removable = false;
    assert_eq!(drive.refusal(), Some(Refusal::Fixed));
    drive.removable = true;
    assert_eq!(drive.refusal(), None);

    let size_bytes = drive.size_bytes;
    drive.size_bytes = 0;
    assert_eq!(drive.refusal(), Some(Refusal::ZeroCapacity));
    drive.size_bytes = size_bytes;
    assert_eq!(drive.refusal(), None);
}
