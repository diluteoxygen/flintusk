#[path = "../../image/tests/support/iso.rs"]
mod disc;

use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const CHUNK: usize = 64 * 1024;
const MIB: usize = 1024 * 1024;
const CAPACITY: usize = 8 * MIB + 4096;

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
fn full_target_reports_each_chunk_and_final_block_in_both_phases() {
    let mut image = disc::iso(b"install", false);
    assert_eq!(image.len(), 96 * 1024);
    let sectors = (image.len() / 512) as u32;
    image[450] = 0x17;
    image[458..462].copy_from_slice(&sectors.to_le_bytes());
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    let plan = FullTargetPlan::new(&mut Cursor::new(&image), CAPACITY as u64, 4096).unwrap();
    assert_eq!(plan.zero_fill_bytes(), (CAPACITY - image.len()) as u64);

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
        |event| events.push((event.phase, event.bytes, event.total)),
    )
    .unwrap();
    assert_eq!(written, CAPACITY as u64);

    let capacity = CAPACITY as u64;
    let total = Some(capacity);
    let four_mib = 4 * MIB as u64;
    let eight_mib = 8 * MIB as u64;
    assert_eq!(
        events,
        [
            (Phase::Writing, four_mib, total),
            (Phase::Writing, eight_mib, total),
            (Phase::Writing, capacity, total),
            (Phase::Verifying, four_mib, total),
            (Phase::Verifying, eight_mib, total),
            (Phase::Verifying, capacity, total),
        ]
    );

    target.file.rewind().unwrap();
    let mut actual = Vec::new();
    target.file.read_to_end(&mut actual).unwrap();
    assert_eq!(actual.len(), CAPACITY);
    assert_eq!(actual[..image.len()], image);
    assert!(actual[image.len()..].iter().all(|&byte| byte == 0));
    assert_eq!(blake3::hash(&actual), expected.finalize());
}
