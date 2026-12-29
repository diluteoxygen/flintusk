#[path = "../../image/tests/support/iso.rs"]
mod disc;

use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const CHUNK: usize = 64 * 1024;
const CAPACITY: usize = 164 * 1024;

struct Target {
    file: File,
    device: Device,
}

impl Read for Target {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let length = buffer.len().min(CHUNK);
        self.file.read(&mut buffer[..length])
    }
}

impl Write for Target {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.file.write(&buffer[..buffer.len().min(CHUNK)])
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
fn full_target_progress_completes_each_phase_once_in_order() {
    let mut image = disc::iso(b"install", false);
    assert_eq!(image.len(), 96 * 1024);
    let sectors = (image.len() / 512) as u32;
    image[450] = 0x17;
    image[458..462].copy_from_slice(&sectors.to_le_bytes());
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    let plan = FullTargetPlan::new(&mut Cursor::new(&image), CAPACITY as u64, 4096).unwrap();
    assert_eq!(plan.zero_fill_bytes(), 68 * 1024);

    let mut expected = blake3::Hasher::new();
    expected.update(&image);
    plan.hash_zero_fill(&mut expected, || false).unwrap();

    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&vec![0xa5; CAPACITY]).unwrap();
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
    };

    let mut events = Vec::new();
    let written = write_image(
        plan.reader(Cursor::new(&image), || false),
        &mut target,
        Options {
            expected_bytes: Some(plan.target_bytes()),
            alignment: 4096,
            queue_depth: 1,
        },
        &AtomicBool::new(false),
        |event| events.push(event),
    )
    .unwrap();
    assert_eq!(written, CAPACITY as u64);

    // The pipeline can coalesce several 64 KiB reads into one progress event.
    let mut remaining = events.as_slice();
    for phase in [Phase::Writing, Phase::Verifying] {
        let mut previous = 0;
        while let Some((event, rest)) = remaining.split_first() {
            assert_eq!(event.phase, phase);
            assert_eq!(event.total, Some(CAPACITY as u64));
            assert!(event.bytes > previous && event.bytes <= CAPACITY as u64);
            previous = event.bytes;
            remaining = rest;
            if previous == CAPACITY as u64 {
                break;
            }
        }
        assert_eq!(previous, CAPACITY as u64);
    }
    assert!(remaining.is_empty());

    target.file.rewind().unwrap();
    let mut actual = Vec::new();
    target.file.read_to_end(&mut actual).unwrap();
    assert_eq!(actual.len(), CAPACITY);
    assert_eq!(actual[..image.len()], image);
    assert!(actual[image.len()..].iter().all(|&byte| byte == 0));
    assert_eq!(blake3::hash(&actual), expected.finalize());
}
