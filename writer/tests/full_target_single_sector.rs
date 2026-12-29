// Exercise the crate-private checked entry point without exposing it publicly.
#[path = "../src/pipeline.rs"]
pub mod pipeline;

use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::FullTargetPlan;
use pipeline::{Options, Phase, write_checked};

const IMAGE_BYTES: usize = 40 * 1024;
const CAPACITY: usize = IMAGE_BYTES + 512;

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
    bytes[IMAGE_BYTES - 1] = 0x5a;
    bytes
}

struct Target {
    file: File,
    device: Device,
}

impl Read for Target {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.file.read(buffer)
    }
}

impl Write for Target {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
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
        self.file.sync_all()
    }
}

#[test]
fn checked_write_fills_and_verifies_one_extra_sector() {
    let image = hybrid();
    let mut source = Cursor::new(&image);
    let plan = FullTargetPlan::new(&mut source, CAPACITY as u64, 512).unwrap();
    assert_eq!(plan.source_bytes(), IMAGE_BYTES as u64);
    assert_eq!(plan.zero_fill_bytes(), 512);
    assert_eq!(plan.target_bytes(), CAPACITY as u64);

    let mut hash = blake3::Hasher::new();
    hash.update(&image);
    plan.hash_zero_fill(&mut hash, || false).unwrap();
    let expected = hash.finalize();
    let mut padded = image.clone();
    padded.extend_from_slice(&[0; 512]);
    assert_eq!(expected, blake3::hash(&padded));

    let mut target = Target {
        file: tempfile::tempfile().unwrap(),
        device: Device {
            id: "fixture".into(),
            label: "TEST".into(),
            size_bytes: CAPACITY as u64,
            removable: true,
            system: false,
            mounted: false,
            unavailable: None,
        },
    };
    target.write_all(&vec![0xa5; CAPACITY]).unwrap();

    let mut completed = Vec::new();
    let written = write_checked(
        plan.reader(source, || false),
        &mut target,
        Options {
            expected_bytes: Some(plan.target_bytes()),
            alignment: 512,
            queue_depth: 1,
        },
        &AtomicBool::new(false),
        |event| {
            assert_eq!(event.total, Some(CAPACITY as u64));
            assert!(event.bytes <= CAPACITY as u64);
            if event.bytes == CAPACITY as u64 {
                completed.push(event.phase);
            }
        },
        expected,
    )
    .unwrap();
    assert_eq!(written, CAPACITY as u64);
    assert_eq!(completed, [Phase::Writing, Phase::Verifying]);

    target.rewind().unwrap();
    let mut stored = Vec::new();
    target.read_to_end(&mut stored).unwrap();
    assert_eq!(stored.len(), CAPACITY);
    assert_eq!(&stored[..IMAGE_BYTES], image);
    assert_eq!(&stored[IMAGE_BYTES..], &[0; 512]);
    assert_eq!(blake3::hash(&stored), expected);
}
