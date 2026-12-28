use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use flintusk_core::{AccessError, Device};
use flintusk_platform::RawDevice;
use flintusk_writer::{Options, Phase, write_image};

struct Target {
    file: File,
    io_calls: Cell<usize>,
    info: Device,
    alignment: usize,
    read_limit: usize,
    read_sizes: Vec<usize>,
    write_limit: usize,
    write_attempts: usize,
    oversized_write_at: Option<u64>,
    interrupt_write: bool,
    disconnect_at: Option<u64>,
    cancel_after_io: Option<(Phase, Arc<AtomicBool>)>,
    synced: Cell<bool>,
    fail_sync: bool,
    fail_rewind: bool,
    rewind_attempts: usize,
    rewind_interruptions: usize,
    cancel_on_interrupted_rewind: Option<Arc<AtomicBool>>,
    wrong_rewind_position: bool,
    wrong_offset: bool,
    truncate_after_sync: Option<u64>,
    corrupt_read_at: Option<u64>,
}

impl Target {
    fn new(size_bytes: u64) -> Self {
        Self {
            file: tempfile::tempfile().unwrap(),
            io_calls: Cell::new(0),
            info: Device {
                id: "fixture".into(),
                label: "TEST".into(),
                size_bytes,
                system: false,
                mounted: false,
                unavailable: None,
                removable: true,
            },
            alignment: 1,
            read_limit: usize::MAX,
            read_sizes: Vec::new(),
            write_limit: usize::MAX,
            write_attempts: 0,
            oversized_write_at: None,
            interrupt_write: false,
            disconnect_at: None,
            cancel_after_io: None,
            synced: Cell::new(false),
            fail_sync: false,
            fail_rewind: false,
            rewind_attempts: 0,
            rewind_interruptions: 0,
            cancel_on_interrupted_rewind: None,
            wrong_rewind_position: false,
            wrong_offset: false,
            truncate_after_sync: None,
            corrupt_read_at: None,
        }
    }

    fn check_buffer(&mut self, buf: &[u8]) -> u64 {
        assert!(buf.as_ptr().addr().is_multiple_of(self.alignment));
        assert!(buf.len().is_multiple_of(self.alignment));
        let offset = self.file.stream_position().unwrap();
        assert!(offset.is_multiple_of(self.alignment as u64));
        assert!(offset + buf.len() as u64 <= self.info.size_bytes);
        offset
    }

    fn copy(&mut self, data: &[u8], options: Options) -> io::Result<u64> {
        write_image(data, self, options, &AtomicBool::new(false), |_| {})
    }
}

impl Read for Target {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.io_calls.set(self.io_calls.get() + 1);
        assert!(self.synced.get());
        let offset = self.check_buffer(buf);
        let limit = buf.len().min(self.read_limit);
        let count = self.file.read(&mut buf[..limit])?;
        self.read_sizes.push(count);
        if let Some((Phase::Verifying, cancel)) = &self.cancel_after_io {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(index) = self.corrupt_read_at.and_then(|at| at.checked_sub(offset))
            && index < count as u64
        {
            buf[index as usize] ^= 1;
        }
        Ok(count)
    }
}

impl Write for Target {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.io_calls.set(self.io_calls.get() + 1);
        self.write_attempts += 1;
        let offset = self.check_buffer(buf);
        self.synced.set(false);
        if std::mem::take(&mut self.interrupt_write) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if self.oversized_write_at == Some(offset) {
            return Ok(buf.len() + self.alignment);
        }
        if self.disconnect_at == Some(offset) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "disconnected"));
        }
        let count = self.file.write(&buf[..buf.len().min(self.write_limit)])?;
        if let Some((Phase::Writing, cancel)) = &self.cancel_after_io {
            cancel.store(true, Ordering::Relaxed);
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.io_calls.set(self.io_calls.get() + 1);
        self.file.flush()
    }
}

impl Seek for Target {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.io_calls.set(self.io_calls.get() + 1);
        if self.synced.get() && pos == SeekFrom::Start(0) {
            self.rewind_attempts += 1;
            if self.rewind_attempts <= self.rewind_interruptions {
                if let Some(cancel) = &self.cancel_on_interrupted_rewind {
                    cancel.store(true, Ordering::Relaxed);
                }
                return Err(io::ErrorKind::Interrupted.into());
            }
            if self.fail_rewind {
                return Err(io::Error::other("rewind failed"));
            }
            if self.wrong_rewind_position {
                return self.file.seek(SeekFrom::Start(1));
            }
        }
        if self.wrong_offset {
            return self.file.seek(SeekFrom::Start(1));
        }
        self.file.seek(pos)
    }
}

impl RawDevice for Target {
    fn device(&self) -> &Device {
        &self.info
    }

    fn sync_all(&self) -> io::Result<()> {
        self.io_calls.set(self.io_calls.get() + 1);
        if self.fail_sync {
            return Err(io::Error::other("sync failed"));
        }
        self.file.sync_all()?;
        if let Some(len) = self.truncate_after_sync {
            assert_eq!(self.file.metadata()?.len(), self.info.size_bytes);
            self.file.set_len(len)?;
        }
        self.synced.set(true);
        Ok(())
    }
}

#[test]
fn retries_short_writes_and_rejects_zero_writes() {
    let mut target = Target::new(8);
    target.write_limit = 3;
    assert_eq!(target.copy(b"abcdefgh", Options::default()).unwrap(), 8);
    target.file.rewind().unwrap();
    let mut data = [0; 8];
    target.file.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"abcdefgh");
    target.write_limit = 0;
    let error = target.copy(b"x", Options::default()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WriteZero);
}

#[test]
fn rejects_oversized_write_count_after_aligned_short_write() {
    let mut target = Target::new(1024);
    target.alignment = 512;
    target.write_limit = 512;
    target.oversized_write_at = Some(512);
    let data = [0x55; 1024];
    let options = Options {
        alignment: target.alignment,
        expected_bytes: Some(data.len() as u64),
        ..Options::default()
    };
    let error = write_image(
        &data[..],
        &mut target,
        options,
        &AtomicBool::new(false),
        |_| panic!("unexpected progress"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(target.write_attempts, 2);
    assert!(!target.synced.get());
    assert!(target.read_sizes.is_empty());
    target.file.rewind().unwrap();
    let mut output = Vec::new();
    target.file.read_to_end(&mut output).unwrap();
    assert_eq!(output, data[..512]);
}

#[test]
fn refuses_wrong_seek_position_and_padding_overflow_before_writing() {
    let mut target = Target::new(u64::MAX);
    let options = Options {
        expected_bytes: Some(u64::MAX),
        alignment: 512,
        ..Options::default()
    };
    let error = target.copy(b"x", options).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(target.io_calls.get(), 0);

    target.wrong_offset = true;
    let error = target.copy(b"x", Options::default()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(target.file.metadata().unwrap().len(), 0);
    assert!(!target.synced.get());
}

#[test]
fn truncated_final_buffer_is_never_padded_and_written() {
    let mut target = Target::new(512);
    target.file.write_all(&[0xa5; 512]).unwrap();
    let options = Options {
        expected_bytes: Some(2),
        alignment: 512,
        ..Options::default()
    };
    let error = target.copy(b"x", options).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    target.file.rewind().unwrap();
    let mut output = [0; 512];
    target.file.read_exact(&mut output).unwrap();
    assert_eq!(output, [0xa5; 512]);
}

#[test]
fn disconnect_after_short_write_preserves_error_and_skips_sync() {
    // The producer must wait for the first buffer before it can read again.
    let size = 4 * 1024 * 1024 + 512;
    let mut target = Target::new(size);
    target.write_limit = 512;
    target.disconnect_at = Some(512);
    let options = Options {
        queue_depth: 1,
        alignment: 512,
        expected_bytes: Some(size),
    };
    let error = write_image(
        io::repeat(0x55).take(size),
        &mut target,
        options,
        &AtomicBool::new(false),
        |_| panic!("incomplete chunk"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotConnected);
    assert_eq!(target.file.metadata().unwrap().len(), 512);
    assert!(!target.synced.get());
    assert!(target.read_sizes.is_empty());
    target.disconnect_at = None;
    assert_verified_write(&mut target, &[0x55; 1024]);
}

#[test]
fn cancellation_stops_partial_and_final_io_before_progress_or_retry() {
    for phase in [Phase::Writing, Phase::Verifying] {
        for limit in [512, 1024] {
            let cancel = Arc::new(AtomicBool::new(false));
            let mut target = Target::new(1024);
            target.write_limit = limit;
            target.read_limit = limit;
            target.cancel_after_io = Some((phase, cancel.clone()));
            let options = Options {
                alignment: 512,
                queue_depth: 1,
                expected_bytes: Some(1024),
            };
            let error = write_image(&[1; 1024][..], &mut target, options, &cancel, |event| {
                assert_ne!(event.phase, phase);
            })
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            if phase == Phase::Writing {
                assert_eq!(target.file.metadata().unwrap().len(), limit as u64);
                assert!(!target.synced.get());
                assert!(target.read_sizes.is_empty());
            } else {
                assert!(target.synced.get());
                assert_eq!(target.read_sizes, [limit]);
            }
        }
    }
}

#[test]
fn worker_panic_is_a_transfer_error_and_retry_uses_fresh_queues() {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("simulated reader failure");
        }
    }

    let mut target = Target::new(512);
    let error = write_image(
        Broken,
        &mut target,
        Options::default(),
        &AtomicBool::new(false),
        |_| panic!("unexpected progress"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert_eq!(target.file.metadata().unwrap().len(), 0);
    assert_verified_write(&mut target, b"ok");
}

#[test]
fn invalid_read_count_and_persistent_interruption_fail_before_writing() {
    struct Source {
        interrupted: bool,
        attempts: usize,
    }

    impl Read for Source {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.attempts += 1;
            if !self.interrupted {
                return Ok(buf.len() + 1);
            }
            if self.attempts > 1000 {
                return Err(io::Error::other("unbounded retries"));
            }
            Err(io::ErrorKind::Interrupted.into())
        }
    }

    for (interrupted, kind) in [
        (true, io::ErrorKind::Interrupted),
        (false, io::ErrorKind::InvalidData),
    ] {
        let mut target = Target::new(512);
        let error = write_image(
            Source {
                interrupted,
                attempts: 0,
            },
            &mut target,
            Options::default(),
            &AtomicBool::new(false),
            |_| panic!("unexpected progress"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), kind);
        assert_eq!(target.file.metadata().unwrap().len(), 0);
        assert!(!target.synced.get());
    }
}

#[test]
fn shared_512e_fixture_has_identical_bytes_and_phases_after_interruption() {
    let mut image = [0x5a; 4096];
    for len in [4096, 3584] {
        image[len..].fill(0);
        let options = Options {
            alignment: 4096,
            expected_bytes: Some(len as u64),
            queue_depth: 1,
        };
        for interrupted in [false, true] {
            let mut target = Target::new(4096);
            target.alignment = 4096;
            target.interrupt_write = interrupted;
            let mut phases = Vec::new();
            let count = write_image(
                &image[..len],
                &mut target,
                options,
                &AtomicBool::new(false),
                |event| {
                    phases.push(event.phase);
                    assert_eq!(event.bytes, len as u64);
                    assert_eq!(event.total, Some(len as u64));
                },
            )
            .unwrap();
            assert_eq!(count, len as u64);
            assert_eq!(phases, [Phase::Writing, Phase::Verifying]);
            assert!(target.synced.get());
            assert_eq!(target.read_sizes, [4096]);
            target.file.rewind().unwrap();
            let mut output = [0; 4096];
            target.file.read_exact(&mut output).unwrap();
            assert_eq!(output, image);
        }
    }
}

#[test]
fn refuses_unavailable_targets_before_io_or_progress_and_verifies_after_clear() {
    struct Source<'a> {
        data: &'a [u8],
        reads: &'a mut usize,
    }

    impl Read for Source<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            *self.reads += 1;
            self.data.read(buf)
        }
    }

    let data = b"image";
    let size = data.len() as u64;
    let cancel = AtomicBool::new(false);
    for (access, message) in [
        (AccessError::InUse, "in use"),
        (AccessError::ReadOnly, "read-only"),
        (AccessError::Ignored, "ignored by UDisks2"),
        (AccessError::Inconsistent, "inconsistent device information"),
    ] {
        let mut target = Target::new(size);
        target.info.unavailable = Some(access);
        let mut reads = 0;
        let mut callbacks = 0;
        let error = write_image(
            Source {
                data,
                reads: &mut reads,
            },
            &mut target,
            Options::default(),
            &cancel,
            |_| callbacks += 1,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), message);
        assert_eq!(reads, 0);
        assert_eq!(target.io_calls.get(), 0);
        assert_eq!(callbacks, 0);

        target.info.unavailable = None;
        let mut verified = 0;
        let written = write_image(
            data.as_slice(),
            &mut target,
            Options::default(),
            &cancel,
            |progress| {
                if progress.phase == Phase::Verifying {
                    verified = progress.bytes;
                }
            },
        )
        .unwrap();
        assert_eq!(written, size);
        assert_eq!(verified, size);
        assert!(target.synced.get());
        assert_eq!(target.read_sizes, [data.len()]);
        target.file.rewind().unwrap();
        let mut output = Vec::new();
        target.file.read_to_end(&mut output).unwrap();
        assert_eq!(output, data);
    }
}

#[test]
fn refuses_unsafe_and_oversized_images_before_writing() {
    let mut target = Target::new(511);
    target.info.system = true;
    assert!(target.copy(b"x", Options::default()).is_err());
    target.info.system = false;
    let oversized = Options {
        expected_bytes: Some(512),
        ..Options::default()
    };
    assert!(target.copy(&[1; 512], oversized).is_err());
    let padded = Options {
        alignment: 512,
        ..Options::default()
    };
    assert!(target.copy(b"x", padded).is_err());
    assert!(target.copy(&[1; 512], Options::default()).is_err());
    assert_eq!(target.file.metadata().unwrap().len(), 0);
}

#[test]
fn rejects_unknown_length_image_when_final_padding_exceeds_capacity() {
    let chunk = 4 * 1024 * 1024;
    let capacity = chunk + 511;
    let sentinel = 0xa5;
    let input = vec![0x3c; chunk + 1];
    let mut target = Target::new(capacity as u64);
    target.alignment = 512;
    target.file.write_all(&vec![sentinel; capacity]).unwrap();

    let options = Options {
        expected_bytes: None,
        alignment: 512,
        ..Options::default()
    };
    let error = target.copy(&input, options).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(target.file.metadata().unwrap().len(), capacity as u64);

    target.file.rewind().unwrap();
    let mut output = Vec::new();
    target.file.read_to_end(&mut output).unwrap();
    assert_eq!(&output[..chunk], &input[..chunk]);
    assert_eq!(&output[chunk..], &[sentinel; 511]);
}

#[test]
fn rejects_empty_and_incorrectly_sized_streams() {
    for data in [b"".as_slice(), b"abc", b"abcde"] {
        let mut target = Target::new(16);
        let options = Options {
            expected_bytes: (!data.is_empty()).then_some(4),
            ..Options::default()
        };
        assert!(target.copy(data, options).is_err());
    }
}

#[test]
fn source_error_at_declared_size_skips_sync_and_verification() {
    struct Source {
        remaining: usize,
    }

    impl Read for Source {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid image trailer",
                ));
            }
            let count = buf.len().min(self.remaining);
            buf[..count].fill(0xab);
            self.remaining -= count;
            Ok(count)
        }
    }

    let size = 4 * 1024 * 1024;
    let source = Source { remaining: size };
    let size = size as u64;
    let mut target = Target::new(size);
    let options = Options {
        expected_bytes: Some(size),
        ..Options::default()
    };
    let mut written = 0;
    let error = write_image(
        source,
        &mut target,
        options,
        &AtomicBool::new(false),
        |progress| {
            assert_eq!(progress.phase, Phase::Writing);
            assert_eq!(progress.total, Some(size));
            written = progress.bytes;
        },
    )
    .unwrap_err();

    assert_eq!(written, size);
    assert_eq!(target.file.metadata().unwrap().len(), size);
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "invalid image trailer");
    assert!(!target.synced.get());
    assert!(target.read_sizes.is_empty());
}

#[test]
fn sync_failure_skips_verification_and_allows_retry() {
    let data = b"abc";
    let mut target = Target::new(data.len() as u64);
    target.fail_sync = true;
    assert_verification_skipped(&mut target, data, "sync failed");
    target.fail_sync = false;
    assert_verified_write(&mut target, data);
}

#[test]
fn rewind_failure_after_sync_skips_verification_and_allows_retry() {
    let data = b"abc";
    let mut target = Target::new(data.len() as u64);
    target.fail_rewind = true;
    assert_verification_skipped(&mut target, data, "rewind failed");
    assert!(target.synced.get());
    target.fail_rewind = false;
    assert_verified_write(&mut target, data);
}

#[test]
fn wrong_rewind_position_after_sync_skips_verification_and_allows_retry() {
    let data = b"abc";
    let mut target = Target::new(data.len() as u64);
    target.wrong_rewind_position = true;
    let error = verification_failure(&mut target, data, &AtomicBool::new(false));
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(target.synced.get());
    target.wrong_rewind_position = false;
    assert_verified_write(&mut target, data);
}

#[test]
fn interrupted_rewind_after_sync_retries_and_verifies() {
    let data = b"abc";
    let mut target = Target::new(data.len() as u64);
    target.rewind_interruptions = 1;
    assert_verified_write(&mut target, data);
    assert_eq!(target.rewind_attempts, 2);
}

#[test]
fn persistent_rewind_interruption_stops_after_65_attempts() {
    let data = b"abc";
    let mut target = Target::new(data.len() as u64);
    target.rewind_interruptions = 65;
    target.fail_rewind = true;
    let error = verification_failure(&mut target, data, &AtomicBool::new(false));
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(target.rewind_attempts, 65);
}

#[test]
fn cancellation_during_interrupted_rewind_prevents_retry() {
    let data = b"abc";
    let mut target = Target::new(data.len() as u64);
    let cancel = Arc::new(AtomicBool::new(false));
    target.rewind_interruptions = 1;
    target.cancel_on_interrupted_rewind = Some(cancel.clone());
    let error = verification_failure(&mut target, data, &cancel);
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert!(cancel.load(Ordering::Relaxed));
    assert_eq!(target.rewind_attempts, 1);
}

fn assert_verification_skipped(target: &mut Target, data: &[u8], message: &str) {
    let error = verification_failure(target, data, &AtomicBool::new(false));
    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert_eq!(error.to_string(), message);
}

fn verification_failure(target: &mut Target, data: &[u8], cancel: &AtomicBool) -> io::Error {
    let error = write_image(data, target, Options::default(), cancel, |progress| {
        assert_ne!(progress.phase, Phase::Verifying)
    })
    .unwrap_err();
    assert!(target.read_sizes.is_empty());
    error
}

fn assert_verified_write(target: &mut Target, data: &[u8]) {
    let size = data.len() as u64;
    let mut verified = 0;
    let written = write_image(
        data,
        target,
        Options::default(),
        &AtomicBool::new(false),
        |progress| {
            if progress.phase == Phase::Verifying {
                verified = progress.bytes;
            }
        },
    )
    .unwrap();
    assert_eq!(written, size);
    assert_eq!(verified, size);
    assert_eq!(target.read_sizes, [data.len()]);
    target.file.rewind().unwrap();
    let mut output = Vec::new();
    target.file.read_to_end(&mut output).unwrap();
    assert_eq!(output, data);
}

#[test]
fn readback_detects_corruption_in_image_data() {
    let mut target = Target::new(8);
    target.corrupt_read_at = Some(0);
    let error = target.copy(b"abc", Options::default()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "verification failed");
}

#[test]
fn readback_detects_corruption_in_alignment_padding() {
    let mut target = Target::new(512);
    target.alignment = 512;
    target.corrupt_read_at = Some(511);
    let options = Options {
        expected_bytes: Some(3),
        alignment: target.alignment,
        ..Options::default()
    };
    let error = target.copy(b"abc", options).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "verification failed");
}

#[test]
fn readback_detects_corruption_in_final_sector_after_full_chunk() {
    let chunk = 4 << 20;
    let sector = 512;
    let mut data = vec![0x55; chunk];
    data.resize(chunk + sector, 0);
    let size = data.len() as u64;
    let mut target = Target::new(size);
    target.alignment = sector;
    let options = Options {
        expected_bytes: Some(size),
        alignment: sector,
        ..Options::default()
    };

    assert_eq!(target.copy(&data, options).unwrap(), size);
    assert_eq!(target.read_sizes, [chunk, sector]);

    target.read_sizes.clear();
    target.corrupt_read_at = Some(size - 1);
    let error = target.copy(&data, options).unwrap_err();
    assert_eq!(target.read_sizes, [chunk, sector]);
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "verification failed");
}

#[test]
fn aligns_io_and_reports_logical_bytes_in_each_phase() {
    let input = vec![0xab; 9 * 1024 * 1024 + 17];
    let size = input.len() as u64;
    let mut target = Target::new(size.next_multiple_of(4096));
    target.alignment = 4096;
    let options = Options {
        expected_bytes: Some(size),
        alignment: target.alignment,
        queue_depth: 1,
    };
    let mut written = 0;
    let mut verified = 0;
    let copied = write_image(
        input.as_slice(),
        &mut target,
        options,
        &AtomicBool::new(false),
        |p| {
            assert_eq!(p.total, Some(size));
            let previous = match p.phase {
                Phase::Writing => {
                    assert_eq!(verified, 0);
                    &mut written
                }
                Phase::Verifying => {
                    assert_eq!(written, size);
                    &mut verified
                }
            };
            assert!((*previous..=size).contains(&p.bytes));
            if p.bytes == size {
                assert_eq!(p.eta, Some(Duration::ZERO));
            }
            *previous = p.bytes;
        },
    )
    .unwrap();
    assert_eq!((copied, written, verified), (size, size, size));
    target.file.rewind().unwrap();
    let mut output = Vec::new();
    target.file.read_to_end(&mut output).unwrap();
    assert_eq!(output.len() as u64, target.info.size_bytes);
    assert!(output.starts_with(&input));
    assert!(output[input.len()..].iter().all(|&b| b == 0));
}

#[test]
fn cancels_before_start_and_while_streaming_without_a_total() {
    let mut target = Target::new(16 * 1024 * 1024);
    let cancel = AtomicBool::new(true);
    assert!(
        write_image(
            b"x".as_slice(),
            &mut target,
            Options::default(),
            &cancel,
            |_| {}
        )
        .is_err()
    );
    assert_eq!(target.file.metadata().unwrap().len(), 0);

    cancel.store(false, Ordering::Relaxed);
    let source = io::repeat(1).take(target.info.size_bytes);
    let result = write_image(source, &mut target, Options::default(), &cancel, |p| {
        assert!(matches!(p.phase, Phase::Writing));
        assert_eq!(p.total, None);
        assert_eq!(p.eta, None);
        if p.bytes > 0 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert!(result.is_err());
    assert!(cancel.load(Ordering::Relaxed));
    assert!(target.file.metadata().unwrap().len() < target.info.size_bytes);
}

#[test]
fn stops_before_retrying_an_unaligned_transfer() {
    let mut target = Target::new(4096);
    target.alignment = 4096;
    target.write_limit = 511;
    let options = Options {
        alignment: 4096,
        queue_depth: 1,
        ..Options::default()
    };
    assert!(target.copy(b"image", options).is_err());
    assert_eq!(target.file.metadata().unwrap().len(), 511);
}

#[test]
fn verification_rejects_unaligned_short_read_without_retrying() {
    let mut target = Target::new(4096);
    target.alignment = 4096;
    target.read_limit = 511;
    let options = Options {
        alignment: target.alignment,
        ..Options::default()
    };
    let error = target.copy(b"image", options).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert_eq!(error.to_string(), "unaligned short read");
    assert_eq!(target.read_sizes, [511]);
}

#[test]
fn verification_rejects_immediate_eof() {
    assert_premature_eof(0, &[]);
}

#[test]
fn verification_rejects_eof_after_aligned_short_read() {
    assert_premature_eof(4096, &[4096]);
}

fn assert_premature_eof(remaining_bytes: u64, reads_before_eof: &[usize]) {
    let mut target = Target::new(8192);
    target.alignment = 4096;
    target.truncate_after_sync = Some(remaining_bytes);
    let options = Options {
        expected_bytes: Some(8192),
        alignment: target.alignment,
        ..Options::default()
    };
    let error = write_image(
        &[1; 8192][..],
        &mut target,
        options,
        &AtomicBool::new(false),
        |progress| {
            if progress.phase == Phase::Verifying {
                assert!(progress.bytes < 8192);
            }
        },
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    let (reads, eof) = target.read_sizes.split_at(reads_before_eof.len());
    assert_eq!(reads, reads_before_eof);
    assert!(!eof.is_empty());
    assert!(eof.iter().all(|&size| size == 0));
}

#[test]
fn verification_retries_aligned_short_read() {
    let mut target = Target::new(8192);
    target.alignment = 4096;
    target.read_limit = 4096;
    let options = Options {
        alignment: target.alignment,
        ..Options::default()
    };
    assert_eq!(target.copy(&[1; 8192], options).unwrap(), 8192);
    assert_eq!(target.read_sizes, [4096, 4096]);
}

#[test]
fn streams_a_compressed_iso_to_the_target() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/empty.iso.gz");
    let source = flintusk_image::open(&path).unwrap();
    let mut target = Target::new(512 * 1024);
    let len = write_image(
        source,
        &mut target,
        Options::default(),
        &AtomicBool::new(false),
        |_| {},
    )
    .unwrap();
    assert_eq!(len, 181 * 2048);
    target.file.seek(SeekFrom::Start(16 * 2048)).unwrap();
    let mut descriptor = [0; 7];
    target.file.read_exact(&mut descriptor).unwrap();
    assert_eq!(&descriptor, b"\x01CD001\x01");
}
