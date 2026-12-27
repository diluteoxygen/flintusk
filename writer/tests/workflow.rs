use flintusk_core::{Device, Refusal};
use flintusk_image::{MediaPhase, MediaProgress, RawImage};
use flintusk_writer::TargetError;
use flintusk_writer::workflow::{Attempt, FlowError, WriteFlow, WriteStage};
use std::io;

fn source() -> RawImage {
    RawImage {
        size_bytes: 100.try_into().unwrap(),
    }
}

fn target() -> Device {
    Device {
        id: "fixture-A".into(),
        label: "TEMP".into(),
        size_bytes: 200,
        system: false,
        removable: true,
        mounted: false,
        unavailable: None,
    }
}

fn ready() -> WriteFlow {
    let mut flow = WriteFlow::default();
    flow.select_source(source()).unwrap();
    flow.select_target(target()).unwrap();
    flow.confirm("fixture-A", "TEMP", 200).unwrap();
    flow
}

fn start(flow: &mut WriteFlow) -> Attempt {
    flow.begin(|id| {
        assert_eq!(id, "fixture-A");
        Ok(Some(target()))
    })
    .unwrap()
}

fn event(phase: MediaPhase, bytes: u64) -> MediaProgress {
    MediaProgress {
        phase,
        bytes,
        total: Some(100),
    }
}

fn cancel_during_finalization(flow: &mut WriteFlow) -> Attempt {
    let run = start(flow);
    for phase in [
        MediaPhase::Writing,
        MediaPhase::Verifying,
        MediaPhase::Finalizing,
    ] {
        flow.progress(run, event(phase, 100)).unwrap();
    }
    flow.cancel(run).unwrap();
    run
}

#[test]
fn policy_capacity_and_exact_confirmation_gate_start() {
    let mut flow = WriteFlow::default();
    assert!(flow.select_target(target()).is_err());
    flow.select_source(source()).unwrap();
    let mut disk = target();
    disk.size_bytes = 99;
    disk.system = true;
    flow.select_target(disk.clone()).unwrap();
    assert_eq!(
        flow.stage(),
        WriteStage::Refused(TargetError::Refused(Refusal::System))
    );
    disk.system = false;
    flow.select_target(disk).unwrap();
    assert_eq!(
        flow.stage(),
        WriteStage::Refused(TargetError::ImageTooLarge)
    );
    assert!(flow.confirm("fixture-A", "TEMP", 99).is_err());
    flow.select_target(target()).unwrap();
    for (id, label, capacity) in [
        ("fixture-B", "TEMP", 200),
        ("fixture-A", "temp", 200),
        ("fixture-A", "TEMP", 100),
    ] {
        assert!(flow.confirm(id, label, capacity).is_err());
        assert!(flow.begin(|_| panic!("not confirmed")).is_err());
    }
    flow.confirm("fixture-A", "TEMP", 200).unwrap();
    flow.select_source(source()).unwrap();
    assert_eq!(flow.stage(), WriteStage::SelectTarget);
    assert!(flow.begin(|_| panic!("source replaced")).is_err());
}

#[test]
fn refresh_consumes_confirmation_even_on_an_error_or_device_replacement() {
    let mut replaced = target();
    replaced.id = "fixture-B".into();
    let mut resized = target();
    resized.size_bytes += 1;
    let mut renamed = target();
    renamed.label = "OTHER".into();
    for changed in [replaced, resized, renamed] {
        let mut flow = ready();
        assert!(matches!(
            flow.begin(|_| Ok(Some(changed))),
            Err(FlowError::TargetChanged)
        ));
        assert_eq!(flow.stage(), WriteStage::Confirm);
        assert!(flow.begin(|_| panic!("stale confirmation")).is_err());
    }
    let mut flow = ready();
    let mut mounted = target();
    mounted.mounted = true;
    assert!(flow.begin(|_| Ok(Some(mounted))).is_err());
    assert_eq!(
        flow.stage(),
        WriteStage::Refused(TargetError::Refused(Refusal::Mounted))
    );
    for unavailable in [Ok(None), Err(io::Error::other("refresh failed"))] {
        let mut flow = ready();
        assert!(flow.begin(|_| unavailable).is_err());
        assert_eq!(flow.stage(), WriteStage::SelectTarget);
        assert!(flow.target().is_none());
    }
}

#[test]
fn only_full_ordered_read_back_and_publication_can_complete() {
    use MediaPhase::{Finalizing, Published, Verifying, Writing};
    let mut flow = ready();
    let run = start(&mut flow);
    assert!(flow.select_target(target()).is_err());
    flow.progress(run, event(Writing, 45)).unwrap();
    for bad in [
        event(Writing, 44),
        event(Writing, 101),
        event(Verifying, 1),
        event(Published, 100),
    ] {
        assert!(flow.progress(run, bad).is_err());
    }
    flow.progress(run, event(Writing, 100)).unwrap();
    assert!(flow.progress(run, event(Finalizing, 100)).is_err());
    flow.progress(run, event(Verifying, 40)).unwrap();
    assert!(flow.progress(run, event(Finalizing, 100)).is_err());
    flow.progress(run, event(Verifying, 100)).unwrap();
    flow.progress(run, event(Finalizing, 100)).unwrap();
    assert_ne!(flow.stage(), WriteStage::Complete);
    flow.progress(run, event(Published, 100)).unwrap();
    assert_eq!(flow.stage(), WriteStage::Complete);
    assert!(flow.cancel(run).is_err());
}

#[test]
fn late_publication_completes_only_with_matching_counts() {
    use MediaPhase::{Finalizing, Published};
    let mut flow = ready();
    let run = cancel_during_finalization(&mut flow);
    assert!(flow.cancel_requested(run));
    let published = event(Published, 100);
    for bad in [
        event(Finalizing, 100),
        event(Published, 99),
        event(Published, 101),
        MediaProgress {
            total: Some(101),
            ..published
        },
        MediaProgress {
            total: None,
            ..published
        },
    ] {
        assert!(flow.progress(run, bad).is_err());
        assert_eq!(flow.stage(), WriteStage::Cancelling);
    }
    flow.progress(run, published).unwrap();
    assert_eq!(flow.stage(), WriteStage::Complete);
    assert!(flow.progress(run, published).is_err());
    assert!(flow.failed(run, io::ErrorKind::Interrupted).is_err());
    assert!(flow.retry().is_err());
}

#[test]
fn cancellation_before_finalizing_rejects_publication() {
    use MediaPhase::{Finalizing, Published, Verifying, Writing};
    let events = [
        event(Writing, 100),
        event(Verifying, 99),
        event(Verifying, 100),
    ];
    for count in 0..=events.len() {
        let mut flow = ready();
        let run = start(&mut flow);
        for &progress in &events[..count] {
            flow.progress(run, progress).unwrap();
        }
        flow.cancel(run).unwrap();
        assert!(flow.progress(run, event(Finalizing, 100)).is_err());
        assert!(flow.progress(run, event(Published, 100)).is_err());
        assert_eq!(flow.stage(), WriteStage::Cancelling);
    }
}

#[test]
fn stale_publication_cannot_complete_a_retry() {
    let mut flow = ready();
    let old = cancel_during_finalization(&mut flow);
    flow.failed(old, io::ErrorKind::Interrupted).unwrap();
    assert_eq!(flow.stage(), WriteStage::Cancelled);
    flow.retry().unwrap();
    flow.select_target(target()).unwrap();
    flow.confirm("fixture-A", "TEMP", 200).unwrap();
    let current = cancel_during_finalization(&mut flow);
    let published = event(MediaPhase::Published, 100);
    assert!(matches!(
        flow.progress(old, published),
        Err(FlowError::StaleAttempt)
    ));
    assert_eq!(flow.stage(), WriteStage::Cancelling);
    flow.progress(current, published).unwrap();
    assert_eq!(flow.stage(), WriteStage::Complete);
}

#[test]
fn cleanup_failure_after_finalizing_remains_a_failure() {
    let mut flow = ready();
    let run = cancel_during_finalization(&mut flow);
    flow.failed(run, io::ErrorKind::Other).unwrap();
    assert!(
        flow.progress(run, event(MediaPhase::Published, 100))
            .is_err()
    );
    assert_eq!(flow.stage(), WriteStage::Failed(io::ErrorKind::Other));
    flow.retry().unwrap();
    assert_eq!(flow.stage(), WriteStage::SelectTarget);
    assert!(flow.target().is_none());
}

#[test]
fn cancellation_waits_for_cleanup_and_retries_ignore_stale_callbacks() {
    let mut flow = ready();
    let old = start(&mut flow);
    flow.progress(old, event(MediaPhase::Writing, 10)).unwrap();
    flow.cancel(old).unwrap();
    assert!(flow.cancel_requested(old));
    assert!(flow.retry().is_err());
    flow.failed(old, io::ErrorKind::Interrupted).unwrap();
    assert_eq!(flow.stage(), WriteStage::Cancelled);
    flow.retry().unwrap();
    assert_eq!(flow.stage(), WriteStage::SelectTarget);
    flow.select_target(target()).unwrap();
    assert!(flow.begin(|_| panic!("retry must reconfirm")).is_err());
    flow.confirm("fixture-A", "TEMP", 200).unwrap();
    let current = start(&mut flow);
    assert!(!flow.cancel_requested(current));
    assert!(flow.progress(old, event(MediaPhase::Writing, 100)).is_err());
    assert!(flow.cancel(old).is_err());
    flow.progress(current, event(MediaPhase::Writing, 100))
        .unwrap();
    flow.progress(current, event(MediaPhase::Verifying, 100))
        .unwrap();
    flow.failed(current, io::ErrorKind::InvalidData).unwrap();
    assert_eq!(flow.stage(), WriteStage::Failed(io::ErrorKind::InvalidData));
    flow.retry().unwrap();
    assert!(flow.target().is_none());
}
