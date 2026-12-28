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
const ALIGNMENT: usize = 4096;
const FINAL_CHUNK: usize = 2 * CHUNK;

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
enum Fault {
    OversizedCount,
    UnalignedShortWrite,
}

struct Target {
    file: File,
    device: Device,
    fault: Option<Fault>,
    writes: usize,
    flushes: usize,
    syncs: Cell<usize>,
    read_bytes: usize,
}

impl Write for Target {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.writes += 1;
        if let Some(fault) = self.fault {
            let offset = self.file.stream_position()? as usize;
            if offset == FINAL_CHUNK {
                assert_eq!(buffer.len(), CHUNK);
                assert!(buffer.iter().all(|&byte| byte == 0));
                let count = match fault {
                    Fault::OversizedCount => ALIGNMENT,
                    Fault::UnalignedShortWrite => {
                        self.fault = None;
                        ALIGNMENT - 1
                    }
                };
                self.file.write_all(&buffer[..count])?;
                return Ok(count);
            }
            if offset == FINAL_CHUNK + ALIGNMENT {
                assert_eq!(buffer.len(), CHUNK - ALIGNMENT);
                self.fault = None;
                return Ok(CHUNK);
            }
        }
        self.file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        self.file.flush()
    }
}

impl Read for Target {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        assert_eq!(self.flushes, 1);
        assert_eq!(self.syncs.get(), 1);
        let count = self.file.read(buffer)?;
        self.read_bytes += count;
        Ok(count)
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
        self.syncs.set(self.syncs.get() + 1);
        self.file.sync_all()
    }
}

#[test]
fn oversized_write_count_after_short_final_zero_fill_write_stops_before_verification() {
    check_failure_and_retry(
        Fault::OversizedCount,
        ALIGNMENT,
        4,
        io::ErrorKind::InvalidData,
        "invalid write count",
    );
}

#[test]
fn unaligned_short_write_in_final_zero_fill_stops_before_verification() {
    check_failure_and_retry(
        Fault::UnalignedShortWrite,
        4095,
        3,
        io::ErrorKind::Other,
        "unaligned short write",
    );
}

fn check_failure_and_retry(
    fault: Fault,
    partial_bytes: usize,
    expected_writes: usize,
    kind: io::ErrorKind,
    message: &str,
) {
    let image = hybrid();
    let mut source = Cursor::new(&image);
    let plan = FullTargetPlan::new(&mut source, CAPACITY as u64, ALIGNMENT as u32).unwrap();
    assert_eq!(plan.zero_fill_bytes(), (2 * CHUNK) as u64);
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
        fault: Some(fault),
        writes: 0,
        flushes: 0,
        syncs: Cell::new(0),
        read_bytes: 0,
    };
    target.file.write_all(&vec![0xa5; CAPACITY]).unwrap();

    let transfer = |target: &mut Target, written: &mut Vec<u64>, verified: &mut Vec<u64>| {
        write_image(
            plan.reader(Cursor::new(&image), || false),
            target,
            Options {
                expected_bytes: Some(plan.target_bytes()),
                alignment: ALIGNMENT,
                queue_depth: 1,
            },
            &AtomicBool::new(false),
            |event| {
                assert_eq!(event.total, Some(CAPACITY as u64));
                match event.phase {
                    Phase::Writing => written.push(event.bytes),
                    Phase::Verifying => verified.push(event.bytes),
                }
            },
        )
    };

    let mut written = Vec::new();
    let mut verified = Vec::new();
    let error = transfer(&mut target, &mut written, &mut verified).unwrap_err();
    assert_eq!(error.kind(), kind);
    assert_eq!(error.to_string(), message);
    assert!(target.fault.is_none());
    assert_eq!(target.writes, expected_writes);
    assert_eq!(written, [CHUNK as u64, FINAL_CHUNK as u64]);
    assert!(verified.is_empty());
    assert_eq!(target.flushes, 0);
    assert_eq!(target.syncs.get(), 0);
    assert_eq!(target.read_bytes, 0);

    let mut stored = Vec::new();
    target.file.rewind().unwrap();
    target.file.read_to_end(&mut stored).unwrap();
    assert_eq!(stored.len(), CAPACITY);
    assert_eq!(stored[..CHUNK], image);
    let end = FINAL_CHUNK + partial_bytes;
    assert!(stored[CHUNK..end].iter().all(|&byte| byte == 0));
    assert!(stored[end..].iter().all(|&byte| byte == 0xa5));

    written.clear();
    let bytes = transfer(&mut target, &mut written, &mut verified).unwrap();
    assert_eq!(bytes, CAPACITY as u64);
    let progress = [CHUNK as u64, FINAL_CHUNK as u64, CAPACITY as u64];
    assert_eq!(written, progress);
    assert_eq!(verified, progress);
    assert_eq!(target.flushes, 1);
    assert_eq!(target.syncs.get(), 1);
    assert_eq!(target.read_bytes, CAPACITY);
    target.file.rewind().unwrap();
    target.file.read_exact(&mut stored).unwrap();
    assert_eq!(stored[..CHUNK], image);
    assert!(stored[CHUNK..].iter().all(|&byte| byte == 0));
}
