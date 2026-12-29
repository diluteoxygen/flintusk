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

#[test]
fn verification_rewind_recovers_after_64_interruptions() {
    let (target, result, verified, expected) = transfer(64);
    assert_eq!(result.unwrap(), CAPACITY as u64);
    assert_eq!(verified, Some(CAPACITY as u64));
    assert_eq!(target.read_bytes, CAPACITY);
    assert_eq!(target.digest.finalize(), expected);
}

#[test]
fn persistent_verification_rewind_interruptions_stop_before_reading() {
    let (target, result, verified, _) = transfer(65);
    let error = result.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(error.to_string(), "rewind interrupted on attempt 65");
    assert_eq!(verified, None);
    assert_eq!(target.read_bytes, 0);
}

struct Target {
    file: File,
    device: Device,
    flushed: bool,
    synced: Cell<bool>,
    interruptions: usize,
    attempts: usize,
    read_bytes: usize,
    digest: blake3::Hasher,
}

impl Seek for Target {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        if position == SeekFrom::Start(0) && self.synced.get() {
            assert_eq!(self.file.stream_position()?, CAPACITY as u64);
            self.attempts += 1;
            assert!(self.attempts <= 65, "unexpected extra verification rewind");
            if self.attempts <= self.interruptions {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    format!("rewind interrupted on attempt {}", self.attempts),
                ));
            }
        }
        self.file.seek(position)
    }
}

impl Write for Target {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        assert!(!self.synced.get());
        self.file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        assert_eq!(self.file.stream_position()?, CAPACITY as u64);
        self.file.flush()?;
        self.flushed = true;
        Ok(())
    }
}

impl Read for Target {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        assert!(self.synced.get());
        assert!(self.attempts > self.interruptions);
        assert_eq!(self.file.stream_position()?, self.read_bytes as u64);
        let count = self.file.read(buffer)?;
        self.digest.update(&buffer[..count]);
        self.read_bytes += count;
        Ok(count)
    }
}

impl RawDevice for Target {
    fn device(&self) -> &Device {
        &self.device
    }

    fn sync_all(&self) -> io::Result<()> {
        assert!(self.flushed);
        self.file.sync_all()?;
        self.synced.set(true);
        Ok(())
    }
}

fn transfer(interruptions: usize) -> (Target, io::Result<u64>, Option<u64>, blake3::Hash) {
    let mut image = disc::iso(b"install", false);
    let sectors = (image.len() / 512) as u32;
    image[450] = 0x17;
    image[458..462].copy_from_slice(&sectors.to_le_bytes());
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    let capacity = CAPACITY as u64;
    let plan = FullTargetPlan::new(&mut Cursor::new(&image), capacity, 4096).unwrap();
    assert_eq!(plan.zero_fill_bytes(), 32 * 1024);
    let mut expected = image.clone();
    expected.resize(CAPACITY, 0);

    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&vec![0xa5; CAPACITY]).unwrap();
    let mut target = Target {
        file,
        device: Device {
            id: "fixture".into(),
            label: "TEST".into(),
            size_bytes: capacity,
            removable: true,
            system: false,
            mounted: false,
            unavailable: None,
        },
        flushed: false,
        synced: Cell::new(false),
        interruptions,
        attempts: 0,
        read_bytes: 0,
        digest: blake3::Hasher::new(),
    };
    let mut written = None;
    let mut verified = None;
    let result = write_image(
        plan.reader(Cursor::new(image), || false),
        &mut target,
        Options {
            expected_bytes: Some(plan.target_bytes()),
            alignment: 4096,
            queue_depth: 1,
        },
        &AtomicBool::new(false),
        |event| {
            assert_eq!(event.total, Some(capacity));
            match event.phase {
                Phase::Writing => written = Some(event.bytes),
                Phase::Verifying => verified = Some(event.bytes),
            }
        },
    );
    assert_eq!(written, Some(capacity));
    assert_eq!(target.attempts, 65);
    let mut stored = Vec::new();
    target.file.rewind().unwrap();
    target.file.read_to_end(&mut stored).unwrap();
    assert_eq!(stored, expected);
    (target, result, verified, blake3::hash(&expected))
}
