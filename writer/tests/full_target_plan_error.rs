use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};

use flintusk_writer::FullTargetPlan;

const ROOT_OFFSET: u64 = 18 * 2048;
const ROOT_ERROR: &str = "injected ISO root read failure";
const IMAGE_BYTES: usize = 20 * 2048;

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

struct RootReadFailure(File);

impl Read for RootReadFailure {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let offset = self.0.stream_position()?;
        if !buffer.is_empty() && (ROOT_OFFSET..ROOT_OFFSET + 2048).contains(&offset) {
            return Err(io::Error::other(ROOT_ERROR));
        }
        self.0.read(buffer)
    }
}

impl Seek for RootReadFailure {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.0.seek(position)
    }
}

#[test]
fn expansion_propagates_iso_root_read_error_and_restores_position() {
    const POSITION: u64 = 123;
    const CAPACITY: u64 = 64 * 1024;
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&hybrid()).unwrap();
    file.seek(SeekFrom::Start(POSITION)).unwrap();

    let mut source = RootReadFailure(file);
    let result = FullTargetPlan::new(&mut source, CAPACITY, 4096);
    assert_eq!(source.stream_position().unwrap(), POSITION);
    let error = result.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Other);
    assert_eq!(error.to_string(), ROOT_ERROR);

    let mut file = source.0;
    let plan = FullTargetPlan::new(&mut file, CAPACITY, 4096).unwrap();
    assert_eq!(plan.source_bytes(), 40 * 1024);
    assert_eq!(plan.zero_fill_bytes(), 24 * 1024);
    assert_eq!(plan.target_bytes(), CAPACITY);
    assert_eq!(file.stream_position().unwrap(), POSITION);
}
