use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const CAPACITY: usize = 65_536;
const ALIGNMENT: u32 = 4096;

fn hybrid() -> Vec<u8> {
    let mut bytes = vec![0; 41_472];
    bytes[450] = 0x17;
    bytes[458] = 81;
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
    bytes[20 * 2048..].fill(0x5a);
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
fn writes_and_verifies_unaligned_hybrid_through_final_sector() {
    let image = hybrid();
    let mut source = Cursor::new(&image);
    let plan = FullTargetPlan::new(&mut source, CAPACITY as u64, ALIGNMENT).unwrap();
    assert_eq!(plan.source_bytes(), 41_472);
    assert_eq!(plan.zero_fill_bytes(), 24_064);
    assert_eq!(plan.target_bytes(), CAPACITY as u64);
    let mut hash = blake3::Hasher::new();
    hash.update(&image);
    plan.hash_zero_fill(&mut hash, || false).unwrap();
    let expected = hash.finalize();

    for corrupt_at in [None, Some(image.len()), Some(CAPACITY - 1)] {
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
        let mut fixture = target.file.try_clone().unwrap();
        let mut completed = Vec::new();
        let result = write_image(
            plan.reader(source.clone(), || false),
            &mut target,
            Options {
                expected_bytes: Some(plan.target_bytes()),
                alignment: ALIGNMENT as usize,
                queue_depth: 1,
            },
            &AtomicBool::new(false),
            |event| {
                assert_eq!(event.total, Some(CAPACITY as u64));
                if event.bytes == CAPACITY as u64 {
                    completed.push(event.phase);
                    if let Some(offset) = corrupt_at.filter(|_| event.phase == Phase::Writing) {
                        fixture.seek(SeekFrom::Start(offset as u64)).unwrap();
                        fixture.write_all(&[1]).unwrap();
                    }
                }
            },
        );
        assert_eq!(completed, [Phase::Writing, Phase::Verifying]);
        target.rewind().unwrap();
        let mut stored = Vec::new();
        target.read_to_end(&mut stored).unwrap();
        assert_eq!(stored.len(), CAPACITY);
        assert_eq!(stored[..image.len()], image);
        if let Some(offset) = corrupt_at {
            let error = result.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "verification failed");
            assert_eq!(stored[offset], 1);
            stored[offset] = 0;
        } else {
            assert_eq!(result.unwrap(), CAPACITY as u64);
            assert_eq!(blake3::hash(&stored), expected);
        }
        assert!(stored[image.len()..].iter().all(|&byte| byte == 0));
    }
}
