#[path = "../../image/tests/support/iso.rs"]
mod disc;

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const MIB: usize = 1024 * 1024;
const IMAGE_BYTES: usize = 4 * MIB;
const CAPACITY: usize = 16 * MIB;
const OFFSET: usize = 10 * MIB + 17;

fn hybrid() -> Vec<u8> {
    let mut image = disc::iso(b"install", false);
    image.resize(IMAGE_BYTES, 0x5a);
    let blocks = (IMAGE_BYTES / 2048) as u32;
    let volume_size = &mut image[16 * 2048 + 80..][..8];
    volume_size[..4].copy_from_slice(&blocks.to_le_bytes());
    volume_size[4..].copy_from_slice(&blocks.to_be_bytes());
    image[450] = 0x17;
    image[458..462].copy_from_slice(&((IMAGE_BYTES / 512) as u32).to_le_bytes());
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    image
}

struct Target {
    file: File,
    device: Device,
    corrupt_on_sync: Cell<bool>,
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
        if self.corrupt_on_sync.replace(false) {
            let mut file = &self.file;
            assert_eq!(file.stream_position()?, CAPACITY as u64);
            file.seek(SeekFrom::Start(OFFSET as u64))?;
            let mut byte = [0];
            file.read_exact(&mut byte)?;
            assert_eq!(byte, [0]);
            file.seek(SeekFrom::Start(OFFSET as u64))?;
            file.write_all(&[1])?;
            file.seek(SeekFrom::End(0))?;
        }
        self.file.sync_all()
    }
}

#[test]
fn detects_interior_zero_fill_corruption_and_restores_zeros_on_retry() {
    let image = hybrid();
    let mut source = Cursor::new(&image);
    let plan = FullTargetPlan::new(&mut source, CAPACITY as u64, 4096).unwrap();
    assert_eq!(plan.zero_fill_bytes(), (12 * MIB) as u64);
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
        corrupt_on_sync: Cell::new(true),
    };
    target.write_all(&vec![0xa5; CAPACITY]).unwrap();

    for corrupt in [true, false] {
        let mut verified = 0;
        let result = write_image(
            plan.reader(source.clone(), || false),
            &mut target,
            Options {
                expected_bytes: Some(plan.target_bytes()),
                alignment: 4096,
                queue_depth: 1,
            },
            &AtomicBool::new(false),
            |event| {
                if event.phase == Phase::Verifying {
                    verified = event.bytes;
                }
            },
        );
        assert_eq!(verified, CAPACITY as u64);
        if corrupt {
            let error = result.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "verification failed");
        } else {
            assert_eq!(result.unwrap(), CAPACITY as u64);
        }

        target.rewind().unwrap();
        let mut stored = Vec::new();
        target.read_to_end(&mut stored).unwrap();
        assert_eq!(stored.len(), CAPACITY);
        assert_eq!(stored[..IMAGE_BYTES], image);
        assert_eq!(stored[OFFSET], u8::from(corrupt));
        assert!(stored[IMAGE_BYTES..OFFSET].iter().all(|&byte| byte == 0));
        assert!(stored[OFFSET + 1..].iter().all(|&byte| byte == 0));
    }
}
