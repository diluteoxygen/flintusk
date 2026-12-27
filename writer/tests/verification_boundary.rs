use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{Options, Phase, write_image};

struct Target {
    file: File,
    device: Device,
    flip_last_byte: bool,
}

impl Read for Target {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.file.read(buffer)?;
        if self.flip_last_byte && count > 2 {
            buffer[2] ^= 1;
        }
        Ok(count)
    }
}

impl Write for Target {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for Target {
    fn seek(&mut self, position: io::SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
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
fn verifies_last_image_byte_before_padding_and_reports_logical_progress() {
    let mut target = Target {
        file: tempfile::tempfile().unwrap(),
        device: Device {
            id: "fixture".into(),
            label: "TEST".into(),
            size_bytes: 512,
            system: false,
            mounted: false,
            unavailable: None,
            removable: true,
        },
        flip_last_byte: false,
    };
    let options = Options {
        expected_bytes: Some(3),
        alignment: 512,
        ..Options::default()
    };
    let mut expected = [0; 512];
    expected[..3].copy_from_slice(b"abc");

    for flip_last_byte in [false, true] {
        target.flip_last_byte = flip_last_byte;
        let mut phases = Vec::new();
        let result = write_image(
            &b"abc"[..],
            &mut target,
            options,
            &AtomicBool::new(false),
            |progress| {
                assert_eq!(progress.bytes, 3);
                assert_eq!(progress.total, Some(3));
                phases.push(progress.phase);
            },
        );
        if flip_last_byte {
            let error = result.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "verification failed");
        } else {
            assert_eq!(result.unwrap(), 3);
        }
        assert_eq!(phases, [Phase::Writing, Phase::Verifying]);
        target.file.rewind().unwrap();
        let mut stored = Vec::new();
        target.file.read_to_end(&mut stored).unwrap();
        assert_eq!(stored, expected);
    }
}
