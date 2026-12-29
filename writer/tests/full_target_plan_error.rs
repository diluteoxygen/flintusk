use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};

use flintusk_writer::FullTargetPlan;

const ROOT_OFFSET: u64 = 18 * 2048;
const ROOT_ERROR: &str = "injected ISO root read failure";
const BACKUP_ERROR: &str = "injected backup GPT signature read failure";
const PARTIAL_BACKUP_ERROR: &str = "injected failure after four backup GPT signature bytes";
const RESTORE_ERROR: &str = "injected source position restore failure";
const IMAGE_BYTES: usize = 20 * 2048;
const POSITION: u64 = 123;
const CAPACITY: u64 = 64 * 1024;

fn hybrid() -> Vec<u8> {
    let mut bytes = vec![0; IMAGE_BYTES];
    bytes[450] = 0x17;
    bytes[458] = 80;
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    let primary = &mut bytes[16 * 2048..];
    primary[..7].copy_from_slice(b"\x01CD001\x01");
    primary[80..88].copy_from_slice(&[20, 0, 0, 0, 0, 0, 0, 20]);
    primary[120..132].copy_from_slice(&[1, 0, 0, 1, 1, 0, 0, 1, 0, 8, 8, 0]);
    let root = &mut primary[156..190];
    root[0] = 34;
    root[2..10].copy_from_slice(&[18, 0, 0, 0, 0, 0, 0, 18]);
    root[10..18].copy_from_slice(&[0, 8, 0, 0, 0, 0, 8, 0]);
    root[25] = 2;
    root[28..33].copy_from_slice(&[1, 0, 0, 1, 1]);
    primary[2048..2055].copy_from_slice(b"\xffCD001\x01");
    bytes
}

struct ReadFailure {
    file: File,
    short_read_at: Option<u64>,
    offsets: std::ops::Range<u64>,
    message: &'static str,
}

impl Read for ReadFailure {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let offset = self.file.stream_position()?;
        if self.short_read_at == Some(offset) {
            let length = buffer.len().min(4);
            return self.file.read(&mut buffer[..length]);
        }
        if !buffer.is_empty() && self.offsets.contains(&offset) {
            return Err(io::Error::other(self.message));
        }
        self.file.read(buffer)
    }
}

impl Seek for ReadFailure {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

struct RestoreFailure {
    file: File,
    fail_restore: bool,
}

impl Read for RestoreFailure {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.file.read(buffer)
    }
}

impl Seek for RestoreFailure {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        if self.fail_restore && position == SeekFrom::Start(POSITION) {
            return Err(io::Error::other(RESTORE_ERROR));
        }
        self.file.seek(position)
    }
}

fn positioned_hybrid() -> File {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&hybrid()).unwrap();
    file.seek(SeekFrom::Start(POSITION)).unwrap();
    file
}

#[test]
fn expansion_propagates_iso_root_read_error_and_restores_position() {
    let mut source = ReadFailure {
        file: positioned_hybrid(),
        short_read_at: None,
        offsets: ROOT_OFFSET..ROOT_OFFSET + 2048,
        message: ROOT_ERROR,
    };
    let result = FullTargetPlan::new(&mut source, CAPACITY, 4096);
    assert_eq!(source.stream_position().unwrap(), POSITION);
    let error = result.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Other);
    assert_eq!(error.to_string(), ROOT_ERROR);

    assert_expansion(&mut source.file);
}

#[test]
fn expansion_propagates_backup_gpt_read_error_and_restores_position() {
    let backup_offset = IMAGE_BYTES as u64 - 512;
    let mut source = ReadFailure {
        file: positioned_hybrid(),
        short_read_at: None,
        offsets: backup_offset..backup_offset + 8,
        message: BACKUP_ERROR,
    };
    let result = FullTargetPlan::new(&mut source, CAPACITY, 4096);
    assert_eq!(source.stream_position().unwrap(), POSITION);
    let error = result.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Other);
    assert_eq!(error.to_string(), BACKUP_ERROR);

    assert_expansion(&mut source.file);
}

#[test]
fn expansion_propagates_partial_backup_gpt_read_error_and_restores_position() {
    let backup_offset = IMAGE_BYTES as u64 - 512;
    let mut source = ReadFailure {
        file: positioned_hybrid(),
        short_read_at: Some(backup_offset),
        offsets: backup_offset + 4..backup_offset + 8,
        message: PARTIAL_BACKUP_ERROR,
    };
    let result = FullTargetPlan::new(&mut source, CAPACITY, 4096);
    assert_eq!(source.stream_position().unwrap(), POSITION);
    let error = result.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Other);
    assert_eq!(error.to_string(), PARTIAL_BACKUP_ERROR);

    source.short_read_at = None;
    source.offsets = 0..0;
    assert_expansion(&mut source);
}

#[test]
fn expansion_rejects_plan_when_restoring_source_position_fails() {
    let mut source = RestoreFailure {
        file: positioned_hybrid(),
        fail_restore: true,
    };
    let error = FullTargetPlan::new(&mut source, CAPACITY, 4096).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Other);
    assert_eq!(error.to_string(), RESTORE_ERROR);

    source.fail_restore = false;
    source.seek(SeekFrom::Start(POSITION)).unwrap();
    assert_expansion(&mut source);
}

fn assert_expansion(source: &mut (impl Read + Seek)) {
    let plan = FullTargetPlan::new(source, CAPACITY, 4096).unwrap();
    assert_eq!(plan.source_bytes(), 40 * 1024);
    assert_eq!(plan.zero_fill_bytes(), 24 * 1024);
    assert_eq!(plan.target_bytes(), CAPACITY);
    assert_eq!(source.stream_position().unwrap(), POSITION);
}
