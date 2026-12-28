use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{Options, Phase, write_image};

struct Target {
    file: File,
    device: Device,
    truncate: bool,
    reads: Vec<usize>,
}

impl Read for Target {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let limit = buf.len().min(512);
        let count = self.file.read(&mut buf[..limit])?;
        self.reads.push(count);
        if self.truncate && self.reads.len() == 1 {
            self.file.set_len(512)?;
        }
        Ok(count)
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
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

impl RawDevice for Target {
    fn device(&self) -> &Device {
        &self.device
    }

    fn sync_all(&self) -> io::Result<()> {
        assert_eq!(self.file.metadata()?.len(), 1024);
        self.file.sync_all()
    }
}

#[test]
fn verification_rejects_eof_after_one_sector_without_partial_progress() {
    let image = [0x5a; 513];
    for truncate in [false, true] {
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
            truncate,
            reads: Vec::new(),
        };
        let mut verified = Vec::new();
        let result = write_image(
            &image[..],
            &mut target,
            Options {
                expected_bytes: Some(513),
                alignment: 512,
                ..Options::default()
            },
            &AtomicBool::new(false),
            |progress| {
                if progress.phase == Phase::Verifying {
                    verified.push(progress.bytes);
                }
            },
        );

        if truncate {
            assert_eq!(target.reads, [512, 0]);
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            assert!(verified.is_empty());
        } else {
            assert_eq!(target.reads, [512, 512]);
            assert_eq!(result.unwrap(), 513);
            assert_eq!(verified, [513]);
            target.file.rewind().unwrap();
            let mut stored = Vec::new();
            target.file.read_to_end(&mut stored).unwrap();
            assert_eq!(stored[..513], image);
            assert_eq!(stored[513..], [0; 511]);
        }
    }
}
