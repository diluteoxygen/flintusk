#[path = "../../image/tests/support/iso.rs"]
mod disc;

use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const CAPACITY: usize = 128 * 1024;
const ALIGNMENT: u32 = 4096;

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

fn transfer(change: impl FnOnce(&mut File), expected_error: Option<ErrorKind>) {
    let mut image = disc::iso(b"fixture", false);
    let sectors = (image.len() / 512) as u32;
    image[450] = 0x17;
    image[458..462].copy_from_slice(&sectors.to_le_bytes());
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    let prefilled = vec![0xa5; CAPACITY];

    let mut source = tempfile::tempfile().unwrap();
    source.write_all(&image).unwrap();
    source.rewind().unwrap();
    let plan = FullTargetPlan::new(&mut source, CAPACITY as u64, ALIGNMENT).unwrap();
    assert_eq!(plan.source_bytes(), image.len() as u64);
    assert_eq!(plan.zero_fill_bytes(), (CAPACITY - image.len()) as u64);
    change(&mut source);
    source.rewind().unwrap();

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
    target.write_all(&prefilled).unwrap();
    let mut verified = Vec::new();
    let result = write_image(
        plan.reader(source, || false),
        &mut target,
        Options {
            expected_bytes: Some(plan.target_bytes()),
            alignment: ALIGNMENT as usize,
            queue_depth: 1,
        },
        &AtomicBool::new(false),
        |event| {
            if event.phase == Phase::Verifying {
                verified.push(event.bytes);
            }
        },
    );
    target.rewind().unwrap();
    let mut stored = Vec::new();
    target.read_to_end(&mut stored).unwrap();
    if let Some(expected) = expected_error {
        assert_eq!(result.unwrap_err().kind(), expected);
        assert_eq!(stored, prefilled);
        assert!(verified.is_empty());
    } else {
        assert_eq!(result.unwrap(), CAPACITY as u64);
        assert_eq!(verified.last(), Some(&(CAPACITY as u64)));
        assert_eq!(stored.len(), CAPACITY);
        assert_eq!(stored[..image.len()], image);
        assert!(stored[image.len()..].iter().all(|&byte| byte == 0));
    }
}

#[test]
fn truncation_after_planning_leaves_target_untouched() {
    transfer(
        |source| {
            source
                .set_len(source.metadata().unwrap().len() - 1)
                .unwrap()
        },
        Some(ErrorKind::UnexpectedEof),
    );
}

#[test]
fn growth_after_planning_leaves_target_untouched() {
    transfer(
        |source| {
            source.seek(SeekFrom::End(0)).unwrap();
            source.write_all(&[0x5a]).unwrap();
        },
        Some(ErrorKind::InvalidData),
    );
}

#[test]
fn unchanged_source_zero_fills_and_verifies_full_target() {
    transfer(|_| {}, None);
}
