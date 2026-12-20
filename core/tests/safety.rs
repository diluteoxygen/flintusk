use flintusk_core::Device;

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
fn each_unsafe_condition_is_sufficient_to_refuse_a_drive() {
    for drive in [
        Device {
            system: true,
            ..removable_drive()
        },
        Device {
            mounted: true,
            ..removable_drive()
        },
        Device {
            removable: false,
            ..removable_drive()
        },
        Device {
            size_bytes: 0,
            ..removable_drive()
        },
    ] {
        assert!(drive.refusal().is_some(), "unexpectedly allowed {drive:?}");
    }
}
