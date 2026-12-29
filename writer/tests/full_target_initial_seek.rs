#[path = "../../image/tests/support/iso.rs"]
mod disc;

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const CAPACITY: usize = 128 * 1024;

enum SeekFault {
    NonzeroOffset,
    PermissionDenied,
}

struct Target {
    file: File,
    device: Device,
    fault: Option<SeekFault>,
    writes: usize,
    flushes: usize,
    syncs: Cell<usize>,
    reads: usize,
}

impl Seek for Target {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        if position == SeekFrom::Start(0) {
            match self.fault {
                Some(SeekFault::NonzeroOffset) => return self.file.seek(SeekFrom::Start(4096)),
                Some(SeekFault::PermissionDenied) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "initial seek denied",
                    ));
                }
                None => {}
            }
        }
        self.file.seek(position)
    }
}

impl Write for Target {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.writes += 1;
        self.file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        self.file.flush()
    }
}

impl Read for Target {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        self.file.read(buffer)
    }
}

impl RawDevice for Target {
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
    let mut target = Target {
        file,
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

    let transfer = |target: &mut Target, verified: &mut Vec<u64>| {
        write_image(
            plan.reader(Cursor::new(&image), || false),
            target,
            Options {
                expected_bytes: Some(plan.target_bytes()),
                alignment: 4096,
                queue_depth: 1,
            },
            &AtomicBool::new(false),
            |event| {
                if matches!(event.phase, Phase::Verifying) {
                    verified.push(event.bytes);
                }
            },
        )
    };

    let mut verified = Vec::new();
    let error = transfer(&mut target, &mut verified).unwrap_err();
    match target.fault.as_ref().unwrap() {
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
    }
    assert_eq!(target.writes, 0);
    assert_eq!(target.flushes, 0);
    assert_eq!(target.syncs.get(), 0);
    assert_eq!(target.reads, 0);
    assert!(verified.is_empty());
    target.file.rewind().unwrap();
    let mut stored = Vec::new();
    target.file.read_to_end(&mut stored).unwrap();
    assert_eq!(stored, sentinel);

    target.fault = None;
    assert_eq!(
        transfer(&mut target, &mut verified).unwrap(),
        CAPACITY as u64
    );
    assert!(target.writes > 0);
    assert_eq!(target.flushes, 1);
    assert_eq!(target.syncs.get(), 1);
    assert!(target.reads > 0);
    assert_eq!(verified.last(), Some(&(CAPACITY as u64)));
    target.file.rewind().unwrap();
    stored.clear();
    target.file.read_to_end(&mut stored).unwrap();
    assert_eq!(stored.len(), CAPACITY);
    assert_eq!(stored[..image.len()], image);
    assert!(stored[image.len()..].iter().all(|&byte| byte == 0));
    assert_eq!(blake3::hash(&stored), expected.finalize());
}
