// Exercise the crate-private checked entry point without exposing it publicly.
#[path = "../src/pipeline.rs"]
pub mod pipeline;

use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::FullTargetPlan;
use pipeline::{Options, Phase, write_checked};

const CAPACITY: u64 = (1 << 32) + 96 * 1024;
const CHUNK: usize = 64 * 1024;
const IMAGE_BYTES: usize = 20 * 2048;

fn hybrid() -> Vec<u8> {
    let mut bytes = vec![0; IMAGE_BYTES];
    bytes[450] = 0x17;
    bytes[458] = 80;
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    let primary = &mut bytes[16 * 2048..];
    primary[..7].copy_from_slice(b"\x01CD001\x01");
    primary[80..88].copy_from_slice(&[20, 0, 0, 0, 0, 0, 0, 20]);
    primary[120..132].copy_from_slice(&[1, 0, 0, 1, 1, 0, 0, 1, 0, 8, 8, 0]);
    let root = &mut primary[156..190];
    root[0] = 34;
    root[2..10].copy_from_slice(&[18, 0, 0, 0, 0, 0, 0, 18]);
    root[10..18].copy_from_slice(&[0, 8, 0, 0, 0, 0, 8, 0]);
    root[25] = 2;
    root[28..33].copy_from_slice(&[1, 0, 0, 1, 1]);
    primary[2048..2055].copy_from_slice(b"\xffCD001\x01");
    *bytes.last_mut().unwrap() = 0xa5;
    bytes
}

#[test]
fn streams_and_cancels_zero_fill_above_four_gib() {
    check_large_plan(CAPACITY, (1_u64 << 32) + 56 * 1024);
}

#[test]
fn streams_and_cancels_zero_fill_at_and_above_two_tib() {
    const TWO_TIB: u64 = 1 << 41;
    check_large_plan(TWO_TIB, TWO_TIB - 40 * 1024);
    check_large_plan(TWO_TIB + 4096, TWO_TIB - 36 * 1024);
}

fn check_large_plan(capacity: u64, expected_padding: u64) {
    let image = hybrid();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&image).unwrap();
    file.rewind().unwrap();

    let plan = FullTargetPlan::new(&mut file, capacity, 4096).unwrap();
    assert_eq!(plan.source_bytes(), 40 * 1024);
    assert_eq!(plan.zero_fill_bytes(), expected_padding);
    assert_eq!(plan.target_bytes(), capacity);

    let mut hash = blake3::Hasher::new();
    hash.update(&image);
    let mut checks = 0;
    let error = plan
        .hash_zero_fill(&mut hash, || {
            checks += 1;
            assert!(checks <= 3);
            checks > 2
        })
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    assert_eq!(checks, 3);
    assert_eq!(hash.finalize(), blake3::hash(&image));

    let mut reader = plan.reader(file, || false);
    let mut buffer = vec![0xff; 2 * CHUNK];
    assert_eq!(reader.read(&mut buffer).unwrap(), CHUNK);
    assert_eq!(&buffer[..IMAGE_BYTES], image);
    assert!(buffer[IMAGE_BYTES..CHUNK].iter().all(|&byte| byte == 0));
    assert!(buffer[CHUNK..].iter().all(|&byte| byte == 0xff));

    buffer.fill(0xff);
    assert_eq!(reader.read(&mut buffer).unwrap(), CHUNK);
    assert!(buffer[..CHUNK].iter().all(|&byte| byte == 0));
    assert!(buffer[CHUNK..].iter().all(|&byte| byte == 0xff));
}

struct Target {
    device: Device,
    file: File,
}

impl Read for Target {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        panic!("verification after cancellation")
    }
}

impl Write for Target {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        panic!("flush after cancellation")
    }
}

impl Seek for Target {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

impl RawDevice for Target {
    fn device(&self) -> &Device {
        &self.device
    }

    fn sync_all(&self) -> io::Result<()> {
        panic!("sync after cancellation")
    }
}

#[test]
fn cancels_checked_write_after_first_four_mib_above_four_gib() {
    const FIRST_WRITE: usize = 4 * 1024 * 1024;
    let image = hybrid();
    let mut source = io::Cursor::new(&image);
    let plan = FullTargetPlan::new(&mut source, CAPACITY, 4096).unwrap();
    let mut target = Target {
        device: Device {
            id: "fixture".into(),
            label: "USB".into(),
            size_bytes: CAPACITY,
            removable: true,
            system: false,
            mounted: false,
            unavailable: None,
        },
        file: tempfile::tempfile().unwrap(),
    };
    target.file.set_len(CAPACITY).unwrap();
    // Make unwritten padding visible and guard the first byte beyond the write.
    target.file.write_all(&vec![0xff; FIRST_WRITE + 1]).unwrap();

    let cancel = AtomicBool::new(false);
    let mut progress = Vec::new();
    let error = write_checked(
        plan.reader(source, || cancel.load(Ordering::Relaxed)),
        &mut target,
        Options {
            expected_bytes: Some(plan.target_bytes()),
            alignment: 4096,
            queue_depth: 1,
        },
        &cancel,
        |event| {
            progress.push((event.phase, event.bytes, event.total));
            cancel.store(true, Ordering::Relaxed);
        },
        // Cancellation must precede the full-target digest comparison.
        blake3::hash(&image),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    assert_eq!(
        progress,
        [(Phase::Writing, FIRST_WRITE as u64, Some(CAPACITY))]
    );
    assert_eq!(target.file.stream_position().unwrap(), FIRST_WRITE as u64);
    assert_eq!(target.file.metadata().unwrap().len(), CAPACITY);

    target.file.rewind().unwrap();
    let mut prefix = vec![0xff; FIRST_WRITE + 1];
    target.file.read_exact(&mut prefix).unwrap();
    assert_eq!(&prefix[..IMAGE_BYTES], image);
    assert!(
        prefix[IMAGE_BYTES..FIRST_WRITE]
            .iter()
            .all(|&byte| byte == 0)
    );
    assert_eq!(prefix[FIRST_WRITE], 0xff);
}
