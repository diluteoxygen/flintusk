#[path = "../../image/tests/support/iso.rs"]
mod disc;

use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::{FullTargetPlan, Options, Phase, write_image};

const CHUNK: usize = 4 * 1024 * 1024;
const CAPACITY: usize = 3 * CHUNK;
const ALIGNMENT: usize = 4096;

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

struct Target {
    file: File,
    device: Device,
    inject_eof: bool,
    read_bytes: usize,
    final_reads: Vec<usize>,
}

impl Read for Target {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        assert_eq!(self.file.stream_position()?, self.read_bytes as u64);
        let short_read = self.inject_eof && self.read_bytes == 2 * CHUNK;
        if self.inject_eof && self.read_bytes >= 2 * CHUNK {
            self.final_reads.push(buffer.len());
            if !short_read {
                assert_eq!(self.read_bytes, 2 * CHUNK + ALIGNMENT);
                return Ok(0);
            }
        }
        let limit = if short_read { ALIGNMENT } else { buffer.len() };
        let count = self.file.read(&mut buffer[..limit])?;
        if short_read {
            assert_eq!(count, ALIGNMENT);
            assert!(buffer[..count].iter().all(|&byte| byte == 0));
        }
        self.read_bytes += count;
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
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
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
fn eof_after_aligned_short_read_in_final_zero_fill_allows_full_retry() {
    let image = hybrid();
    let capacity = CAPACITY as u64;
    let mut target = Target {
        file: tempfile::tempfile().unwrap(),
        device: Device {
            id: "fixture".into(),
            label: "TEST".into(),
            size_bytes: capacity,
            removable: true,
            system: false,
            mounted: false,
            unavailable: None,
        },
        inject_eof: true,
        read_bytes: 0,
        final_reads: Vec::new(),
    };
    target.file.write_all(&vec![0xa5; CAPACITY]).unwrap();
    let progress = [CHUNK as u64, (2 * CHUNK) as u64, capacity];
    for inject_eof in [true, false] {
        target.inject_eof = inject_eof;
        target.read_bytes = 0;
        target.final_reads.clear();
        let mut source = Cursor::new(&image);
        let plan = FullTargetPlan::new(&mut source, capacity, ALIGNMENT as u32).unwrap();
        assert_eq!(plan.zero_fill_bytes(), (2 * CHUNK) as u64);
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
            &AtomicBool::new(false),
            |event| {
                assert_eq!(event.total, Some(capacity));
                match event.phase {
                    Phase::Writing => written.push(event.bytes),
                    Phase::Verifying => verified.push(event.bytes),
                }
            },
        );

        assert_eq!(written, progress);
        if inject_eof {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            assert_eq!(target.final_reads, [CHUNK, CHUNK - ALIGNMENT]);
            assert_eq!(target.read_bytes, 2 * CHUNK + ALIGNMENT);
            assert_eq!(verified, progress[..2]);
        } else {
            assert_eq!(result.unwrap(), capacity);
            assert_eq!(target.read_bytes, CAPACITY);
            assert_eq!(verified, progress);
        }
        target.file.rewind().unwrap();
        let mut stored = Vec::new();
        target.file.read_to_end(&mut stored).unwrap();
        assert_eq!(stored.len(), CAPACITY);
        assert_eq!(stored[..CHUNK], image);
        assert!(stored[CHUNK..].iter().all(|&byte| byte == 0));
    }
}
