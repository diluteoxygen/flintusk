use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{Options, Phase, Progress, write_image};

const DENIED: &str = "verification read denied at offset 512";

enum SecondRead {
    Deny,
    Corrupt,
    Unchanged,
}

struct Target {
    file: File,
    device: Device,
    reads: usize,
    second_read: SecondRead,
}

impl Read for Target {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        assert!(buf.as_ptr().addr().is_multiple_of(512));
        match self.reads {
            1 => {
                assert_eq!(self.file.stream_position()?, 0);
                assert_eq!(buf.len(), 1024);
                self.file.read_exact(&mut buf[..512])?;
                Ok(512)
            }
            2 => {
                assert_eq!(self.file.stream_position()?, 512);
                assert_eq!(buf.len(), 512);
                if matches!(self.second_read, SecondRead::Deny) {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, DENIED));
                }
                self.file.read_exact(buf)?;
                if matches!(self.second_read, SecondRead::Corrupt) {
                    buf[0] ^= 1;
                }
                Ok(512)
            }
            _ => panic!("unexpected third verification read"),
        }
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
        &self.device
    }

    fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }
}

fn verify(second_read: SecondRead, progress: impl FnMut(Progress)) -> io::Result<u64> {
    let mut target = Target {
        file: tempfile::tempfile().unwrap(),
        device: Device {
            id: "fixture".into(),
            label: "TEST".into(),
            size_bytes: 1024,
            system: false,
            mounted: false,
            unavailable: None,
            removable: true,
        },
        reads: 0,
        second_read,
    };
    let result = write_image(
        &[0x5a; 513][..],
        &mut target,
        Options {
            alignment: 512,
            ..Options::default()
        },
        &AtomicBool::new(false),
        progress,
    );
    assert_eq!(target.reads, 2);
    result
}

#[test]
fn verification_propagates_read_error_without_reporting_partial_progress() {
    let error = verify(SecondRead::Deny, |progress| {
        assert_ne!(progress.phase, Phase::Verifying);
    })
    .unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(error.to_string(), DENIED);
}

#[test]
fn verification_detects_corruption_at_offset_512() {
    let error = verify(SecondRead::Corrupt, |_| {}).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "verification failed");
}

#[test]
fn verification_accepts_unchanged_short_reads() {
    let bytes = verify(SecondRead::Unchanged, |_| {}).unwrap();
    assert_eq!(bytes, 513);
}
