#[path = "../../image/tests/support/iso.rs"]
mod disc;

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const CAPACITY: usize = 128 * 1024;

enum SeekFault {
    NonzeroOffset,
    PermissionDenied,
    Interrupted(usize),
    Recovering(usize),
    Cancel,
    CancelInterrupted,
}

struct Target<'a> {
    file: File,
    device: Device,
    cancel: &'a AtomicBool,
    fault: Option<SeekFault>,
    writes: usize,
    flushes: usize,
    syncs: Cell<usize>,
    reads: usize,
}

impl Seek for Target<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        assert!(
            !self.cancel.load(Ordering::Relaxed),
            "seek after cancellation"
        );
        if position == SeekFrom::Start(0) {
            match &mut self.fault {
                Some(SeekFault::NonzeroOffset) => return self.file.seek(SeekFrom::Start(4096)),
                Some(SeekFault::PermissionDenied) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "initial seek denied",
                    ));
                }
                Some(SeekFault::Recovering(attempts)) => {
                    *attempts += 1;
                    if *attempts <= 64 {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    assert_eq!(*attempts, 65);
                    let offset = self.file.seek(position)?;
                    assert_eq!(offset, 0);
                    self.fault = None;
                    return Ok(offset);
                }
                Some(SeekFault::Interrupted(attempts)) => {
                    *attempts += 1;
                    assert!(*attempts <= 65, "unexpected extra initial seek");
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        format!("initial seek interrupted on attempt {attempts}"),
                    ));
                }
                Some(SeekFault::CancelInterrupted) => {
                    self.cancel.store(true, Ordering::Relaxed);
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Some(SeekFault::Cancel) => {
                    let offset = self.file.seek(position)?;
                    self.cancel.store(true, Ordering::Relaxed);
                    return Ok(offset);
                }
                None => {}
            }
        }
        self.file.seek(position)
    }
}

impl Write for Target<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        assert!(self.fault.is_none(), "write before successful initial seek");
        self.writes += 1;
        self.file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        self.file.flush()
    }
}

impl Read for Target<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        self.file.read(buffer)
    }
}

impl RawDevice for Target<'_> {
    fn device(&self) -> &Device {
        &self.device
    }

    fn sync_all(&self) -> io::Result<()> {
        self.syncs.set(self.syncs.get() + 1);
        self.file.sync_all()
    }
}

#[test]
fn nonzero_initial_seek_preserves_full_target_and_allows_retry() {
    check_initial_seek(SeekFault::NonzeroOffset);
}

#[test]
fn denied_initial_seek_preserves_full_target_and_allows_retry() {
    check_initial_seek(SeekFault::PermissionDenied);
}

#[test]
fn persistent_initial_seek_interruptions_preserve_full_target_and_allow_retry() {
    check_initial_seek(SeekFault::Interrupted(0));
}

#[test]
fn initial_seek_succeeds_after_64_interruptions() {
    check_initial_seek(SeekFault::Recovering(0));
}

#[test]
fn cancellation_during_successful_initial_seek_preserves_full_target_and_allows_retry() {
    check_initial_seek(SeekFault::Cancel);
}

#[test]
fn cancellation_during_interrupted_initial_seek_preserves_full_target_and_allows_retry() {
    check_initial_seek(SeekFault::CancelInterrupted);
}

fn check_initial_seek(fault: SeekFault) {
    let mut image = disc::iso(b"install", false);
    let sectors = (image.len() / 512) as u32;
    image[450] = 0x17;
    image[458..462].copy_from_slice(&sectors.to_le_bytes());
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    let plan = FullTargetPlan::new(&mut Cursor::new(&image), CAPACITY as u64, 4096).unwrap();
    assert_eq!(plan.zero_fill_bytes(), 32 * 1024);
    let mut expected = blake3::Hasher::new();
    expected.update(&image);
    plan.hash_zero_fill(&mut expected, || false).unwrap();

    let sentinel = vec![0xa5; CAPACITY];
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&sentinel).unwrap();
    let cancel = AtomicBool::new(false);
    let mut target = Target {
        file,
        cancel: &cancel,
        device: Device {
            id: "fixture".into(),
            label: "TEST".into(),
            size_bytes: CAPACITY as u64,
            removable: true,
            system: false,
            mounted: false,
            unavailable: None,
        },
        fault: Some(fault),
        writes: 0,
        flushes: 0,
        syncs: Cell::new(0),
        reads: 0,
    };

    let mut written = Vec::new();
    let mut transfer = |target: &mut Target<'_>, verified: &mut Vec<u64>| {
        write_image(
            plan.reader(Cursor::new(&image), || false),
            target,
            Options {
                expected_bytes: Some(plan.target_bytes()),
                alignment: 4096,
                queue_depth: 1,
            },
            &cancel,
            |event| {
                assert_eq!(event.total, Some(CAPACITY as u64));
                match event.phase {
                    Phase::Writing => written.push(event.bytes),
                    Phase::Verifying => verified.push(event.bytes),
                }
            },
        )
    };

    let mut verified = Vec::new();
    if !matches!(target.fault, Some(SeekFault::Recovering(_))) {
        let error = transfer(&mut target, &mut verified).unwrap_err();
        check_refusal(&mut target, error, &sentinel);
        assert!(verified.is_empty());
        target.fault = None;
        cancel.store(false, Ordering::Relaxed);
    }
    assert_eq!(
        transfer(&mut target, &mut verified).unwrap(),
        CAPACITY as u64
    );
    assert!(target.writes > 0);
    assert_eq!(target.flushes, 1);
    assert_eq!(target.syncs.get(), 1);
    assert!(target.reads > 0);
    assert_eq!(written.last(), Some(&(CAPACITY as u64)));
    assert_eq!(verified.last(), Some(&(CAPACITY as u64)));
    target.file.rewind().unwrap();
    let mut stored = Vec::new();
    target.file.read_to_end(&mut stored).unwrap();
    assert_eq!(stored.len(), CAPACITY);
    assert_eq!(stored[..image.len()], image);
    assert!(stored[image.len()..].iter().all(|&byte| byte == 0));
    assert_eq!(blake3::hash(&stored), expected.finalize());
}

fn check_refusal(target: &mut Target<'_>, error: io::Error, sentinel: &[u8]) {
    match target.fault.as_ref().unwrap() {
        SeekFault::Recovering(_) => unreachable!(),
        SeekFault::NonzeroOffset => {
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "failed to seek to start");
            assert_eq!(target.file.stream_position().unwrap(), 4096);
        }
        SeekFault::PermissionDenied => {
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(error.to_string(), "initial seek denied");
            assert_eq!(target.file.stream_position().unwrap(), CAPACITY as u64);
        }
        SeekFault::Interrupted(attempts) => {
            assert_eq!(*attempts, 65);
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert_eq!(error.to_string(), "initial seek interrupted on attempt 65");
            assert_eq!(target.file.stream_position().unwrap(), CAPACITY as u64);
        }
        SeekFault::Cancel | SeekFault::CancelInterrupted => {
            assert!(target.cancel.load(Ordering::Relaxed));
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert_eq!(error.to_string(), "cancelled");
            let position = if matches!(target.fault, Some(SeekFault::CancelInterrupted)) {
                CAPACITY as u64
            } else {
                0
            };
            assert_eq!(target.file.stream_position().unwrap(), position);
        }
    }
    assert_eq!(target.writes, 0);
    assert_eq!(target.flushes, 0);
    assert_eq!(target.syncs.get(), 0);
    assert_eq!(target.reads, 0);
    target.file.rewind().unwrap();
    let mut stored = Vec::new();
    target.file.read_to_end(&mut stored).unwrap();
    assert_eq!(stored, sentinel);
}
