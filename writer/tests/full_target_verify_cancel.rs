#[path = "../../image/tests/support/iso.rs"]
mod disc;

use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const CHUNK: usize = 4 * 1024 * 1024;
const ALIGNMENT: usize = 4096;
const CAPACITY: usize = 3 * CHUNK;

fn hybrid() -> Vec<u8> {
    let mut image = disc::iso(b"install", false);
    image.resize(CHUNK, 0x5a);
    let blocks = (CHUNK / 2048) as u32;
    let volume_size = &mut image[16 * 2048 + 80..][..8];
    volume_size[..4].copy_from_slice(&blocks.to_le_bytes());
    volume_size[4..].copy_from_slice(&blocks.to_be_bytes());
    image[450] = 0x17;
    image[458..462].copy_from_slice(&((CHUNK / 512) as u32).to_le_bytes());
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    image
}

struct Target<'a> {
    file: File,
    device: Device,
    cancel: &'a AtomicBool,
    cancel_at: Option<usize>,
    read_bytes: usize,
}

impl Read for Target<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        assert!(
            !self.cancel.load(Ordering::Relaxed),
            "read after cancellation"
        );
        let count = self.file.read(buffer)?;
        self.read_bytes += count;
        if self.cancel_at == Some(self.read_bytes) {
            self.cancel.store(true, Ordering::Relaxed);
        }
        Ok(count)
    }
}

impl Write for Target<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for Target<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

impl RawDevice for Target<'_> {
    fn device(&self) -> &Device {
        &self.device
    }

    fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }
}

fn transfer(image: &[u8], target: &mut Target<'_>) -> (io::Result<u64>, Vec<u64>) {
    let mut source = Cursor::new(image);
    let plan = FullTargetPlan::new(&mut source, CAPACITY as u64, ALIGNMENT as u32).unwrap();
    assert_eq!(plan.zero_fill_bytes(), (2 * CHUNK) as u64);
    let cancel = target.cancel;
    let mut verified = Vec::new();
    let result = write_image(
        plan.reader(source, || cancel.load(Ordering::Relaxed)),
        target,
        Options {
            expected_bytes: Some(plan.target_bytes()),
            alignment: ALIGNMENT,
            queue_depth: 1,
        },
        cancel,
        |event| {
            assert_eq!(event.total, Some(CAPACITY as u64));
            if event.phase == Phase::Verifying {
                verified.push(event.bytes);
            }
        },
    );
    (result, verified)
}

fn assert_contents(file: &mut File, image: &[u8]) {
    file.rewind().unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes.len(), CAPACITY);
    assert_eq!(&bytes[..CHUNK], image);
    assert!(bytes[CHUNK..].iter().all(|&byte| byte == 0));
}

#[test]
fn cancel_after_first_zero_fill_read_then_retry_full_verification() {
    let image = hybrid();
    let cancel = AtomicBool::new(false);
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
        cancel: &cancel,
        cancel_at: Some(2 * CHUNK),
        read_bytes: 0,
    };
    target.file.write_all(&vec![0xa5; CAPACITY]).unwrap();

    let (result, verified) = transfer(&image, &mut target);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert!(target.cancel.load(Ordering::Relaxed));
    assert_eq!(target.read_bytes, 2 * CHUNK);
    assert_eq!(verified, [CHUNK as u64]);
    assert_contents(&mut target.file, &image);

    target.cancel_at = None;
    target.cancel.store(false, Ordering::Relaxed);
    target.read_bytes = 0;
    let (result, verified) = transfer(&image, &mut target);
    assert_eq!(result.unwrap(), CAPACITY as u64);
    assert_eq!(target.read_bytes, CAPACITY);
    assert_eq!(
        verified,
        [CHUNK as u64, (2 * CHUNK) as u64, CAPACITY as u64]
    );
    assert_contents(&mut target.file, &image);
}
