use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{Options, Phase, write_image};

struct Target {
    file: File,
    device: Device,
    reads: Vec<(u64, Option<usize>)>,
}

impl Read for Target {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let offset = self.file.stream_position()?;
        if self.reads.len() == 1 {
            self.reads.push((offset, None));
            return Err(ErrorKind::Interrupted.into());
        }
        let limit = buf.len().min(512);
        let count = self.file.read(&mut buf[..limit])?;
        self.reads.push((offset, Some(count)));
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

#[test]
fn verification_retries_interrupted_read_at_the_same_offset() {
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
        reads: Vec::new(),
    };
    let mut image = [0x55; 513];
    image[512] = 0xaa;
    let mut verified = None;
    let written = write_image(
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
                verified = Some(progress.bytes);
            }
        },
    )
    .unwrap();

    assert_eq!(written, 513);
    assert_eq!(
        target.reads,
        [(0, Some(512)), (512, None), (512, Some(512))]
    );
    assert_eq!(verified, Some(513));
}
