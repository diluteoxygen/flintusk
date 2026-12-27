use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{Options, Phase, write_image};

struct Target {
    file: File,
    info: Device,
}

impl Read for Target {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl Write for Target {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for Target {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

impl RawDevice for Target {
    fn device(&self) -> &Device {
        &self.info
    }

    fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }
}

#[test]
fn cancels_on_first_verification_progress_and_retries_on_same_file() {
    let input = vec![0x3c; 4 * 1024 * 1024 + 1];
    let len = input.len() as u64;
    let mut target = Target {
        file: tempfile::tempfile().unwrap(),
        info: Device {
            id: "fixture".into(),
            label: "TEST".into(),
            size_bytes: len.next_multiple_of(512),
            system: false,
            mounted: false,
            unavailable: None,
            removable: true,
        },
    };
    let options = Options {
        expected_bytes: Some(len),
        alignment: 512,
        ..Options::default()
    };
    let cancel = AtomicBool::new(false);
    let mut verification = Vec::new();
    let error = write_image(
        input.as_slice(),
        &mut target,
        options,
        &cancel,
        |progress| {
            if progress.phase == Phase::Verifying {
                verification.push(progress);
                cancel.store(true, Ordering::Relaxed);
            }
        },
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(error.to_string(), "cancelled");
    assert_eq!(verification.len(), 1);
    assert_eq!(verification[0].total, Some(len));
    assert!(verification[0].bytes > 0 && verification[0].bytes < len);

    cancel.store(false, Ordering::Relaxed);
    let mut verified = 0;
    let written = write_image(
        input.as_slice(),
        &mut target,
        options,
        &cancel,
        |progress| {
            if progress.phase == Phase::Verifying {
                verified = progress.bytes;
            }
        },
    )
    .unwrap();
    assert_eq!(written, len);
    assert_eq!(verified, len);
}
