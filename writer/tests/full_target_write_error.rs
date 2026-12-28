#[path = "../../image/tests/support/iso.rs"]
mod disc;

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const CHUNK: usize = 4 * 1024 * 1024;
const ALIGNMENT: usize = 4096;
const FINAL_CHUNK: usize = 2 * CHUNK;
const CAPACITY: usize = 3 * CHUNK;
const PREFILL: u8 = 0xa5;
const WRITE_ERROR: &str = "injected zero-fill write error";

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
enum WriteMode {
    Normal,
    Fail,
    FailAfterShortWrite,
    ZeroAfterShortWrite,
    InterruptAfterShortWrite,
    PersistentlyInterruptedAfterShortWrite,
    CancelAfterShortWrite,
    CancelOnInterrupt,
    Recover,
}

struct Target<'a> {
    cancel: &'a AtomicBool,
    file: File,
    device: Device,
    fail_at: Option<u64>,
    mode: WriteMode,
    final_writes: Vec<(u64, usize)>,
    flushes: usize,
    syncs: Cell<usize>,
    reads: usize,
    read_bytes: usize,
}

impl Read for Target<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        assert_eq!(self.flushes, 1);
        assert_eq!(self.syncs.get(), 1);
        assert!(
            self.fail_at.is_none() && !self.cancel.load(Ordering::Relaxed),
            "verification started after a write error"
        );
        let count = self.file.read(buffer)?;
        self.read_bytes += count;
        Ok(count)
    }
}

impl Write for Target<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let position = self.file.stream_position()?;
        if position >= FINAL_CHUNK as u64 {
            let limit = match self.mode {
                WriteMode::CancelAfterShortWrite => 1,
                WriteMode::InterruptAfterShortWrite => 3,
                WriteMode::PersistentlyInterruptedAfterShortWrite => 1 + 65,
                _ => 2,
            };
            assert!(self.final_writes.len() < limit, "unexpected final write");
            self.final_writes.push((position, buffer.len()));
            if matches!(self.mode, WriteMode::PersistentlyInterruptedAfterShortWrite)
                && self.final_writes.len() > 1
            {
                let attempt = self.final_writes.len() - 1;
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    format!("zero-fill remainder interrupted on attempt {attempt}"),
                ));
            }
            if self.final_writes.len() == 2
                && matches!(
                    self.mode,
                    WriteMode::InterruptAfterShortWrite | WriteMode::CancelOnInterrupt
                )
            {
                if matches!(self.mode, WriteMode::CancelOnInterrupt) {
                    self.cancel.store(true, Ordering::Relaxed);
                }
                return Err(io::ErrorKind::Interrupted.into());
            }
        }
        if self.fail_at == Some(position) {
            if matches!(self.mode, WriteMode::ZeroAfterShortWrite) {
                return Ok(0);
            }
            return Err(io::Error::new(io::ErrorKind::StorageFull, WRITE_ERROR));
        }
        if position == FINAL_CHUNK as u64 && !matches!(self.mode, WriteMode::Normal) {
            assert_eq!(buffer.len(), CHUNK);
            self.file.write_all(&buffer[..ALIGNMENT])?;
            if matches!(self.mode, WriteMode::CancelAfterShortWrite) {
                self.cancel.store(true, Ordering::Relaxed);
            }
            return Ok(ALIGNMENT);
        }
        self.file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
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
        self.syncs.set(self.syncs.get() + 1);
        self.file.sync_all()
    }
}

fn transfer(mode: WriteMode) -> io::Result<u64> {
    let fail_at = match mode {
        WriteMode::Fail => Some(FINAL_CHUNK as u64),
        WriteMode::FailAfterShortWrite | WriteMode::ZeroAfterShortWrite => {
            Some((FINAL_CHUNK + ALIGNMENT) as u64)
        }
        WriteMode::Normal
        | WriteMode::Recover
        | WriteMode::InterruptAfterShortWrite
        | WriteMode::PersistentlyInterruptedAfterShortWrite
        | WriteMode::CancelAfterShortWrite
        | WriteMode::CancelOnInterrupt => None,
    };
    let image = hybrid();
    let mut source = Cursor::new(&image);
    let plan = FullTargetPlan::new(&mut source, CAPACITY as u64, ALIGNMENT as u32).unwrap();
    assert_eq!(plan.zero_fill_bytes(), (2 * CHUNK) as u64);
    let cancel = AtomicBool::new(false);
    let mut target = Target {
        cancel: &cancel,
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
        fail_at,
        mode,
        final_writes: Vec::new(),
        flushes: 0,
        syncs: Cell::new(0),
        reads: 0,
        read_bytes: 0,
    };
    target.file.write_all(&vec![PREFILL; CAPACITY]).unwrap();
    let mut written = Vec::new();
    let mut verified = Vec::new();
    let result = write_image(
        plan.reader(source, || false),
        &mut target,
        Options {
            expected_bytes: Some(plan.target_bytes()),
            alignment: ALIGNMENT,
            queue_depth: 1,
        },
        &cancel,
        |event| {
            assert_eq!(event.total, Some(CAPACITY as u64));
            match event.phase {
                Phase::Writing => written.push(event.bytes),
                Phase::Verifying => verified.push(event.bytes),
            }
        },
    );

    let remainder = ((FINAL_CHUNK + ALIGNMENT) as u64, CHUNK - ALIGNMENT);
    if matches!(mode, WriteMode::CancelAfterShortWrite) {
        assert_eq!(target.final_writes, [(FINAL_CHUNK as u64, CHUNK)]);
    } else if matches!(mode, WriteMode::PersistentlyInterruptedAfterShortWrite) {
        assert_eq!(target.final_writes[0], (FINAL_CHUNK as u64, CHUNK));
        assert_eq!(target.final_writes[1..], [remainder; 65]);
    } else if matches!(mode, WriteMode::InterruptAfterShortWrite) {
        assert_eq!(
            target.final_writes,
            [(FINAL_CHUNK as u64, CHUNK), remainder, remainder]
        );
    } else if matches!(
        mode,
        WriteMode::Recover | WriteMode::ZeroAfterShortWrite | WriteMode::CancelOnInterrupt
    ) {
        assert_eq!(
            target.final_writes,
            [(FINAL_CHUNK as u64, CHUNK), remainder]
        );
    }
    let end = if matches!(
        mode,
        WriteMode::CancelAfterShortWrite
            | WriteMode::CancelOnInterrupt
            | WriteMode::PersistentlyInterruptedAfterShortWrite
    ) {
        remainder.0
    } else {
        fail_at.unwrap_or(CAPACITY as u64)
    };
    let progress = [CHUNK as u64, FINAL_CHUNK as u64, CAPACITY as u64];
    if end < CAPACITY as u64 {
        assert_eq!(written, progress[..2]);
        assert!(verified.is_empty());
        assert_eq!(target.flushes, 0);
        assert_eq!(target.syncs.get(), 0);
        assert_eq!(target.reads, 0);
        assert_eq!(target.read_bytes, 0);
    } else {
        assert_eq!(written, progress);
        assert_eq!(verified, progress);
        assert_eq!(target.flushes, 1);
        assert_eq!(target.syncs.get(), 1);
        assert_eq!(target.read_bytes, CAPACITY);
    }
    target.file.rewind().unwrap();
    let mut stored = Vec::new();
    target.file.read_to_end(&mut stored).unwrap();
    assert_eq!(stored.len(), CAPACITY);
    assert_eq!(stored[..CHUNK], image);
    assert!(stored[CHUNK..end as usize].iter().all(|&byte| byte == 0));
    assert!(stored[end as usize..].iter().all(|&byte| byte == PREFILL));
    result
}

#[test]
fn write_error_after_one_zero_fill_chunk_stops_before_verification() {
    let error = transfer(WriteMode::Fail).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    assert_eq!(error.to_string(), WRITE_ERROR);
}

#[test]
fn aligned_short_write_in_final_zero_fill_chunk_propagates_storage_full() {
    let error = transfer(WriteMode::FailAfterShortWrite).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    assert_eq!(error.to_string(), WRITE_ERROR);
}

#[test]
fn aligned_short_write_in_final_zero_fill_chunk_stops_on_zero_write() {
    let error = transfer(WriteMode::ZeroAfterShortWrite).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WriteZero);
}

#[test]
fn aligned_short_write_in_final_zero_fill_chunk_retries_remainder() {
    assert_eq!(transfer(WriteMode::Recover).unwrap(), CAPACITY as u64);
}

#[test]
fn interrupted_after_aligned_short_write_in_final_zero_fill_chunk_retries_remainder() {
    assert_eq!(
        transfer(WriteMode::InterruptAfterShortWrite).unwrap(),
        CAPACITY as u64
    );
}

#[test]
fn persistent_interruptions_after_final_short_write_stop_at_retry_limit() {
    let error = transfer(WriteMode::PersistentlyInterruptedAfterShortWrite).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(
        error.to_string(),
        "zero-fill remainder interrupted on attempt 65"
    );
}

#[test]
fn cancellation_after_final_short_write_stops_before_retry() {
    let error = transfer(WriteMode::CancelAfterShortWrite).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn cancellation_on_interrupted_final_short_write_stops_before_retry() {
    let error = transfer(WriteMode::CancelOnInterrupt).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn successful_transfer_verifies_full_capacity() {
    assert_eq!(transfer(WriteMode::Normal).unwrap(), CAPACITY as u64);
}
