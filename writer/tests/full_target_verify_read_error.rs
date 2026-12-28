#[path = "../../image/tests/support/iso.rs"]
mod disc;

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const CHUNK: usize = 4 * 1024 * 1024;
const CAPACITY: usize = 3 * CHUNK;
const READ_ERROR: &str = "verification read denied at offset 8388608";
const FINAL_ERROR: &str = "verification read interrupted on attempt 65";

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
enum ReadFault {
    None,
    Denied,
    Oversized,
    PersistentInterrupted,
    Interrupted { corrupt_last_byte: bool },
}

struct Target<'a> {
    file: &'a mut File,
    device: Device,
    fault: ReadFault,
    retries: usize,
    written: usize,
    flushes: usize,
    syncs: Cell<usize>,
    read_errors: usize,
    read_bytes: usize,
}

impl Read for Target<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        assert_eq!(self.syncs.get(), 1);
        let offset = self.file.stream_position()?;
        assert_eq!(offset, self.read_bytes as u64);
        let mut buffer = buffer;
        if self.read_bytes >= 2 * CHUNK {
            match self.fault {
                ReadFault::Denied => {
                    self.read_errors += 1;
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, READ_ERROR));
                }
                ReadFault::Interrupted { .. }
                | ReadFault::PersistentInterrupted
                | ReadFault::Oversized
                    if self.read_bytes == 2 * CHUNK =>
                {
                    assert_eq!(buffer.len(), CHUNK);
                    buffer = &mut buffer[..4096];
                }
                ReadFault::Interrupted { .. }
                | ReadFault::PersistentInterrupted
                | ReadFault::Oversized => {
                    assert_eq!(offset, (2 * CHUNK + 4096) as u64);
                    assert_eq!(buffer.len(), CHUNK - 4096);
                    if matches!(self.fault, ReadFault::Oversized) {
                        self.read_errors += 1;
                        return Ok(CHUNK);
                    }
                    if matches!(self.fault, ReadFault::PersistentInterrupted) {
                        self.read_errors += 1;
                        assert!(
                            self.read_errors <= 65,
                            "verification retried past the limit"
                        );
                        if self.read_errors == 65 {
                            return Err(io::Error::new(io::ErrorKind::Interrupted, FINAL_ERROR));
                        }
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    if self.read_errors == 0 {
                        self.read_errors += 1;
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    self.retries += 1;
                }
                ReadFault::None => {}
            }
        }
        let count = self.file.read(buffer)?;
        self.read_bytes += count;
        if self.read_bytes == CAPACITY
            && matches!(
                self.fault,
                ReadFault::Interrupted {
                    corrupt_last_byte: true
                }
            )
        {
            buffer[count - 1] ^= 1;
        }
        Ok(count)
    }
}

impl Write for Target<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let count = self.file.write(buffer)?;
        self.written += count;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        assert_eq!(self.written, CAPACITY);
        self.flushes += 1;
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
        assert_eq!(self.flushes, 1);
        self.syncs.set(self.syncs.get() + 1);
        self.file.sync_all()
    }
}

#[test]
fn tail_read_error_stops_verification_and_allows_retry() {
    let mut file = tempfile::tempfile().unwrap();
    for fault in [ReadFault::Denied, ReadFault::None] {
        verify(&mut file, fault);
    }
}

#[test]
fn oversized_count_after_short_tail_read_stops_verification_and_allows_retry() {
    let mut file = tempfile::tempfile().unwrap();
    verify(&mut file, ReadFault::Oversized);
    verify(&mut file, ReadFault::None);
}

#[test]
fn persistent_interruptions_after_short_tail_read_stop_verification_and_allow_retry() {
    let mut file = tempfile::tempfile().unwrap();
    verify(&mut file, ReadFault::PersistentInterrupted);
    verify(&mut file, ReadFault::None);
}

#[test]
fn interrupted_after_short_tail_read_retries_at_unread_offset() {
    let mut file = tempfile::tempfile().unwrap();
    verify(
        &mut file,
        ReadFault::Interrupted {
            corrupt_last_byte: false,
        },
    );
    verify(
        &mut file,
        ReadFault::Interrupted {
            corrupt_last_byte: true,
        },
    );
}

fn verify(file: &mut File, fault: ReadFault) {
    let image = hybrid();
    let capacity = CAPACITY as u64;
    file.rewind().unwrap();
    file.write_all(&vec![0xa5; CAPACITY]).unwrap();
    let mut source = Cursor::new(&image);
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
        fault,
        retries: 0,
        written: 0,
        flushes: 0,
        syncs: Cell::new(0),
        read_errors: 0,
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
                Phase::Verifying => verified.push(event.bytes),
            }
        },
    );

    let progress = [CHUNK as u64, (2 * CHUNK) as u64, capacity];
    assert_eq!(written, progress);
    assert_eq!(target.written, CAPACITY);
    assert_eq!(target.flushes, 1);
    assert_eq!(target.syncs.get(), 1);
    if matches!(fault, ReadFault::Oversized) {
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "invalid read count");
        assert_eq!(target.read_errors, 1);
        assert_eq!(target.read_bytes, 2 * CHUNK + 4096);
        assert_eq!(verified, progress[..2]);
    } else if matches!(fault, ReadFault::PersistentInterrupted) {
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(error.to_string(), FINAL_ERROR);
        assert_eq!(target.read_errors, 65);
        assert_eq!(target.read_bytes, 2 * CHUNK + 4096);
        assert_eq!(verified, progress[..2]);
    } else if matches!(fault, ReadFault::Denied) {
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), READ_ERROR);
        assert_eq!(target.read_errors, 1);
        assert_eq!(target.read_bytes, 2 * CHUNK);
        assert_eq!(verified, progress[..2]);
    } else {
        if let ReadFault::Interrupted { corrupt_last_byte } = fault {
            assert_eq!(target.read_errors, 1);
            assert_eq!(target.retries, 1);
            if corrupt_last_byte {
                assert_eq!(result.unwrap_err().to_string(), "verification failed");
            } else {
                assert_eq!(result.unwrap(), capacity);
            }
        } else {
            assert_eq!(result.unwrap(), capacity);
            assert_eq!(target.read_errors, 0);
        }
        assert_eq!(target.read_bytes, CAPACITY);
        assert_eq!(verified, progress);
    }

    file.rewind().unwrap();
    let mut stored = Vec::new();
    file.read_to_end(&mut stored).unwrap();
    assert_eq!(stored.len(), CAPACITY);
    assert_eq!(stored[..CHUNK], image);
    assert!(stored[CHUNK..].iter().all(|&byte| byte == 0));
}
