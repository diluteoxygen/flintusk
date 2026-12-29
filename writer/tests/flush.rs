use std::cell::Cell;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{Options, write_image};

const IMAGE: &[u8] = b"test image";

struct Target<'a> {
    file: File,
    device: Device,
    cancel: &'a AtomicBool,
    flush_error: Option<ErrorKind>,
    interrupt_sync: Cell<bool>,
    synced: Cell<bool>,
    cancel_on_interrupt: bool,
    flushes: usize,
    syncs: Cell<usize>,
    read_back: Vec<u8>,
}

impl Target<'_> {
    fn transfer(&mut self) -> io::Result<u64> {
        let cancel = self.cancel;
        write_image(IMAGE, self, Options::default(), cancel, |_| {})
    }
}

impl Read for Target<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        assert!(self.synced.get());
        let count = self.file.read(buf)?;
        self.read_back.extend_from_slice(&buf[..count]);
        Ok(count)
    }
}

impl Write for Target<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        assert_eq!(self.file.stream_position()?, IMAGE.len() as u64);
        assert_eq!(self.syncs.get(), 0);
        self.flushes += 1;
        if let Some(error) = self.flush_error.take() {
            if self.cancel_on_interrupt && error == ErrorKind::Interrupted {
                self.cancel.store(true, Ordering::Relaxed);
            }
            return Err(error.into());
        }
        self.file.flush()
    }
}

impl Seek for Target<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if self.flushes > 0 {
            assert!(self.synced.get());
        }
        self.file.seek(pos)
    }
}

impl RawDevice for Target<'_> {
    fn device(&self) -> &Device {
        &self.device
    }

    fn sync_all(&self) -> io::Result<()> {
        assert!(self.flushes > 0);
        self.syncs.set(self.syncs.get() + 1);
        if self.interrupt_sync.replace(false) {
            if self.cancel_on_interrupt {
                self.cancel.store(true, Ordering::Relaxed);
            }
            return Err(ErrorKind::Interrupted.into());
        }
        self.file.sync_all()?;
        self.synced.set(true);
        Ok(())
    }
}

fn target(cancel: &AtomicBool, flush_error: Option<ErrorKind>) -> Target<'_> {
    Target {
        file: tempfile::tempfile().unwrap(),
        device: Device {
            id: "fixture".into(),
            label: "TEST".into(),
            size_bytes: IMAGE.len() as u64,
            system: false,
            mounted: false,
            unavailable: None,
            removable: true,
        },
        cancel,
        flush_error,
        interrupt_sync: Cell::new(false),
        synced: Cell::new(false),
        cancel_on_interrupt: false,
        flushes: 0,
        syncs: Cell::new(0),
        read_back: Vec::new(),
    }
}

#[test]
fn flush_failure_stops_before_sync_and_verification() {
    let cancel = AtomicBool::new(false);
    let mut target = target(&cancel, Some(ErrorKind::BrokenPipe));
    assert_eq!(target.transfer().unwrap_err().kind(), ErrorKind::BrokenPipe);
    assert_eq!(target.flushes, 1);
    assert_eq!(target.syncs.get(), 0);
    assert!(target.read_back.is_empty());
}

#[test]
fn interrupted_flush_retries_before_sync_and_verification() {
    let cancel = AtomicBool::new(false);
    let mut target = target(&cancel, Some(ErrorKind::Interrupted));
    assert_eq!(target.transfer().unwrap(), IMAGE.len() as u64);
    assert_eq!(target.flushes, 2);
    assert_eq!(target.syncs.get(), 1);
    assert_eq!(target.read_back, IMAGE);
}

#[test]
fn cancellation_stops_interrupted_flush_before_retry() {
    let cancel = AtomicBool::new(false);
    let mut target = target(&cancel, Some(ErrorKind::Interrupted));
    target.cancel_on_interrupt = true;
    let error = target.transfer().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    assert_eq!(error.to_string(), "cancelled");
    assert_eq!(target.flushes, 1);
    assert_eq!(target.syncs.get(), 0);
    assert!(target.read_back.is_empty());
}

#[test]
fn interrupted_sync_retries_before_verification() {
    let cancel = AtomicBool::new(false);
    let mut target = target(&cancel, None);
    target.interrupt_sync.set(true);
    assert_eq!(target.transfer().unwrap(), IMAGE.len() as u64);
    assert_eq!(target.flushes, 1);
    assert_eq!(target.syncs.get(), 2);
    assert_eq!(target.read_back, IMAGE);
}

#[test]
fn cancellation_stops_interrupted_sync_before_retry_and_verification() {
    let cancel = AtomicBool::new(false);
    let mut target = target(&cancel, None);
    target.interrupt_sync.set(true);
    target.cancel_on_interrupt = true;
    let error = target.transfer().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    assert_eq!(error.to_string(), "cancelled");
    assert_eq!(target.flushes, 1);
    assert_eq!(target.syncs.get(), 1);
    assert!(target.read_back.is_empty());
}
