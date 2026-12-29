use flintusk_core::{AccessError, Confirmation, ConfirmationError, Device};

fn drive() -> Device {
    Device {
        id: "usb-1".into(),
        label: "Rescue USB".into(),
        size_bytes: 8 << 30,
        system: false,
        mounted: false,
        unavailable: None,
        removable: true,
    }
}

fn confirm(devices: &[Device]) -> Result<Confirmation, ConfirmationError> {
    Confirmation::new(devices, "usb-1", "8589934592", "Rescue USB")
}

#[test]
fn recheck_selects_the_fresh_record_even_after_reordering() {
    let other = Device {
        id: "usb-2".into(),
        label: "Backup".into(),
        ..drive()
    };
    let confirmed = confirm(&[drive(), other.clone()]).unwrap();
    let fresh = [other, drive()];
    assert!(std::ptr::eq(confirmed.recheck(&fresh).unwrap(), &fresh[1]));
}

#[test]
fn requires_the_displayed_byte_count_and_label_verbatim() {
    for (bytes, label) in [
        ("8589934593", "Rescue USB"),
        ("08589934592", "Rescue USB"),
        ("+8589934592", "Rescue USB"),
        ("8 GiB", "Rescue USB"),
        ("8589934592", "rescue USB"),
        ("8589934592", "Rescue USB "),
    ] {
        assert_eq!(
            Confirmation::new(&[drive()], "usb-1", bytes, label).unwrap_err(),
            ConfirmationError::Mismatch
        );
    }
}

#[test]
fn rejects_invalid_identity_even_when_copied_exactly() {
    for (id, label) in [
        ("", "Rescue USB"),
        ("usb-1\n", "Rescue USB"),
        ("usb-1", ""),
        ("usb-1", "  "),
        ("usb-1", "USB\tBackup"),
        ("usb-1", "USB\u{202e}Backup"),
        ("usb-1", "USB\u{200b}Backup"),
        ("usb-1", "U\u{405}B"),
    ] {
        let disk = Device {
            id: id.into(),
            label: label.into(),
            ..drive()
        };
        assert_eq!(
            Confirmation::new(&[disk], id, "8589934592", label).unwrap_err(),
            ConfirmationError::InvalidIdentity
        );
    }
}

#[test]
fn rejects_labels_that_cannot_fit_one_confirmation_line() {
    let label = "A".repeat(4095);
    let disk = Device {
        label: label.clone(),
        ..drive()
    };
    assert_eq!(
        Confirmation::new(&[disk], "usb-1", "8589934592", &label).unwrap_err(),
        ConfirmationError::InvalidIdentity
    );
}

fn refused_at_either_check(devices: &[Device], expected: ConfirmationError) {
    assert_eq!(confirm(devices).unwrap_err(), expected);
    let confirmed = confirm(&[drive()]).unwrap();
    assert_eq!(confirmed.recheck(devices).unwrap_err(), expected);
}

#[test]
fn refuses_missing_ambiguous_or_changed_targets() {
    let other_id = Device {
        id: "usb-2".into(),
        ..drive()
    };
    let renamed = Device {
        label: "Backup".into(),
        ..drive()
    };
    refused_at_either_check(&[], ConfirmationError::Missing);
    refused_at_either_check(std::slice::from_ref(&other_id), ConfirmationError::Missing);
    refused_at_either_check(&[drive(), other_id], ConfirmationError::Ambiguous);
    refused_at_either_check(&[drive(), renamed.clone()], ConfirmationError::Ambiguous);
    refused_at_either_check(&[renamed], ConfirmationError::Mismatch);
    let resized = Device {
        size_bytes: drive().size_bytes + 1,
        ..drive()
    };
    refused_at_either_check(&[resized], ConfirmationError::Mismatch);
}

#[test]
fn refuses_duplicate_size_and_label_even_when_the_other_disk_is_unsafe() {
    let other = Device {
        id: "usb-2".into(),
        ..drive()
    };
    for conflict in [
        Device {
            mounted: true,
            ..other.clone()
        },
        Device {
            removable: false,
            ..other.clone()
        },
        Device {
            system: true,
            ..other.clone()
        },
        Device {
            unavailable: Some(AccessError::InUse),
            ..other
        },
    ] {
        refused_at_either_check(&[drive(), conflict.clone()], ConfirmationError::Ambiguous);
        refused_at_either_check(&[conflict, drive()], ConfirmationError::Ambiguous);

        let remaining = [drive()];
        let confirmed = confirm(&remaining).unwrap();
        assert!(std::ptr::eq(
            confirmed.recheck(&remaining).unwrap(),
            &remaining[0]
        ));
    }
}

#[test]
fn checks_safety_again_after_confirmation() {
    for disk in [
        Device {
            mounted: true,
            ..drive()
        },
        Device {
            system: true,
            ..drive()
        },
        Device {
            removable: false,
            ..drive()
        },
        Device {
            unavailable: Some(AccessError::InUse),
            ..drive()
        },
        Device {
            size_bytes: 0,
            ..drive()
        },
    ] {
        let reason = disk.refusal().unwrap();
        refused_at_either_check(&[disk], ConfirmationError::Refused(reason));
    }
}
