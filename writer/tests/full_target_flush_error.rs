#[path = "../../image/tests/support/iso.rs"]
mod disc;

use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const CHUNK: usize = 4 * 1024 * 1024;
const CAPACITY: usize = 3 * CHUNK;
const FLUSH_ERROR: &str = "injected full-target flush error";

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

#[derive(Clone, Copy)]
enum Flush {
    StorageFull,
    Interrupted(usize),
    Success,
}

struct Target<'a> {
    file: &'a mut File,
    device: Device,
    flush: Flush,
    written: usize,
    flushes: usize,
    syncs: &'a AtomicUsize,
    reads: usize,
    read_bytes: usize,
}

impl Read for Target<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        assert_eq!(self.syncs.load(Ordering::SeqCst), 1);
        self.reads += 1;
        let count = self.file.read(buffer)?;
        self.read_bytes += count;
        Ok(count)
    }
}

impl Write for Target<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        assert_eq!(self.flushes, 0);
        let count = self.file.write(buffer)?;
        self.written += count;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        assert_eq!(self.written, CAPACITY);
        self.flushes += 1;
        match self.flush {
            Flush::StorageFull => Err(io::Error::new(io::ErrorKind::StorageFull, FLUSH_ERROR)),
            Flush::Interrupted(count) if self.flushes <= count => {
                assert!(self.flushes <= 65, "excess flush retries");
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    format!("injected flush interruption {}", self.flushes),
                ))
            }
            Flush::Interrupted(_) | Flush::Success => self.file.flush(),
        }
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
        let expected = match self.flush {
            Flush::Interrupted(count) => count + 1,
            _ => 1,
        };
        assert_eq!(self.flushes, expected);
        assert_eq!(self.syncs.load(Ordering::SeqCst), 0);
        self.file.sync_all()?;
        self.syncs.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[test]
fn flush_error_after_zero_fill_stops_verification_and_allows_retry() {
    check_flush_failure(
        Flush::StorageFull,
        1,
        io::ErrorKind::StorageFull,
        FLUSH_ERROR,
    );
}

#[test]
fn interrupted_flush_after_zero_fill_exhausts_retries_and_allows_retry() {
    check_flush_failure(
        Flush::Interrupted(65),
        65,
        io::ErrorKind::Interrupted,
        "injected flush interruption 65",
    );
}

#[test]
fn flush_recovers_after_64_interruptions_following_zero_fill() {
    let mut file = tempfile::tempfile().unwrap();
    check_flush(&mut file, &hybrid(), Flush::Interrupted(64), 65, None);
}

fn check_flush_failure(failure: Flush, attempts: usize, kind: io::ErrorKind, message: &str) {
    let image = hybrid();
    let mut file = tempfile::tempfile().unwrap();
    check_flush(&mut file, &image, failure, attempts, Some((kind, message)));
    check_flush(&mut file, &image, Flush::Success, 1, None);
}

fn check_flush(
    file: &mut File,
    image: &[u8],
    flush: Flush,
    attempts: usize,
    failure: Option<(io::ErrorKind, &str)>,
) {
    let capacity = CAPACITY as u64;
    let syncs = AtomicUsize::new(0);
    file.rewind().unwrap();
    file.write_all(&vec![0xa5; CAPACITY]).unwrap();
    let mut source = Cursor::new(image);
    let plan = FullTargetPlan::new(&mut source, capacity, 4096).unwrap();
    assert_eq!(plan.zero_fill_bytes(), (2 * CHUNK) as u64);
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
        flush,
        written: 0,
        flushes: 0,
        syncs: &syncs,
        reads: 0,
        read_bytes: 0,
    };
    let mut written = Vec::new();
    let mut verified = Vec::new();
    let result = write_image(
        plan.reader(source, || false),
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
                Phase::Writing => written.push(event.bytes),
                Phase::Verifying => {
                    assert_eq!(syncs.load(Ordering::SeqCst), 1);
                    verified.push(event.bytes);
                }
            }
        },
    );

    let progress = [CHUNK as u64, (2 * CHUNK) as u64, capacity];
    assert_eq!(written, progress);
    assert_eq!(target.written, CAPACITY);
    assert_eq!(target.flushes, attempts);
    if let Some((kind, message)) = failure {
        assert_eq!(target.syncs.load(Ordering::SeqCst), 0);
        let error = result.unwrap_err();
        assert_eq!(error.kind(), kind);
        assert_eq!(error.to_string(), message);
        assert_eq!(target.reads, 0);
        assert!(verified.is_empty());
    } else {
        assert_eq!(result.unwrap(), capacity);
        assert_eq!(target.syncs.load(Ordering::SeqCst), 1);
        assert!(target.reads > 0);
        assert_eq!(verified, progress);
        assert_eq!(target.read_bytes, CAPACITY);
    }

    file.rewind().unwrap();
    let mut stored = Vec::new();
    file.read_to_end(&mut stored).unwrap();
    assert_eq!(stored.len(), CAPACITY);
    assert_eq!(&stored[..CHUNK], image);
    assert!(stored[CHUNK..].iter().all(|&byte| byte == 0));
}
