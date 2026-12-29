use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, Write};

use flintusk_writer::FullTargetPlan;

const CHUNK: usize = 4096;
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
    *bytes.last_mut().unwrap() = 0xa5;
    bytes
}

fn fixture() -> (File, FullTargetPlan, Vec<u8>) {
    let image = hybrid();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&image).unwrap();
    file.rewind().unwrap();
    let plan = FullTargetPlan::new(&mut file, (image.len() + CHUNK) as u64, CHUNK as u32).unwrap();
    (file, plan, image)
}

struct OversizedCount {
    file: File,
    reads: usize,
}

impl Read for OversizedCount {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        match self.reads {
            1 => {
                assert_eq!(buffer.len(), IMAGE_BYTES);
                self.file.read_exact(&mut buffer[..CHUNK])?;
                Ok(CHUNK)
            }
            2 => {
                assert_eq!(buffer.len(), IMAGE_BYTES - CHUNK);
                self.file.read_exact(buffer)?;
                Ok(buffer.len() + 1)
            }
            _ => panic!("source read after oversized count"),
        }
    }
}

#[test]
fn oversized_count_after_short_read_withholds_source_and_padding() {
    let (file, plan, image) = fixture();
    let mut source = OversizedCount { file, reads: 0 };
    let mut reader = plan.reader(&mut source, || false);
    let mut buffer = vec![0xff; image.len() + CHUNK];
    let error = reader.read(&mut buffer).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert_eq!(buffer[image.len()..], [0xff; CHUNK]);

    for _ in 0..2 {
        assert!(reader.read(&mut buffer).is_err());
    }
    drop(reader);
    assert_eq!(source.reads, 2);
}

struct InterruptedSource {
    file: File,
    reads: usize,
}

impl Read for InterruptedSource {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        match self.reads {
            1 => {
                self.file.read_exact(&mut buffer[..CHUNK])?;
                Ok(CHUNK)
            }
            2 => Err(ErrorKind::Interrupted.into()),
            _ => panic!("source read after interruption"),
        }
    }
}

#[test]
fn interrupted_short_read_permanently_fails_read_exact_until_fresh_reader() {
    let (file, plan, image) = fixture();
    let mut source = InterruptedSource { file, reads: 0 };
    let mut reader = plan.reader(&mut source, || false);
    let mut buffer = vec![0xff; image.len() + CHUNK];

    let error = reader.read_exact(&mut buffer).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Other);
    for _ in 0..2 {
        assert_eq!(
            reader.read(&mut buffer).unwrap_err().kind(),
            ErrorKind::Other
        );
    }
    drop(reader);
    assert_eq!(source.reads, 2);
    assert_eq!(buffer[..CHUNK], image[..CHUNK]);
    assert_eq!(buffer[image.len()..], [0xff; CHUNK]);

    source.file.rewind().unwrap();
    let mut fresh = plan.reader(source.file, || false);
    buffer.fill(0xff);
    fresh.read_exact(&mut buffer).unwrap();
    assert_eq!(buffer[..image.len()], image);
    assert_eq!(buffer[image.len()..], [0; CHUNK]);
}

#[test]
fn honest_reader_returns_complete_padded_target() {
    let (file, plan, mut expected) = fixture();
    expected.resize(expected.len() + CHUNK, 0);
    let mut reader = plan.reader(file, || false);
    let mut output = Vec::new();
    reader.read_to_end(&mut output).unwrap();
    assert_eq!(output, expected);
}

struct FragmentedSource(File);

impl Read for FragmentedSource {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer.len().min(511);
        self.0.read(&mut buffer[..limit])
    }
}

#[test]
fn fragmented_source_returns_complete_padded_target_and_stable_eof() {
    let (file, plan, mut expected) = fixture();
    expected.extend_from_slice(&[0; CHUNK]);
    let mut reader = plan.reader(FragmentedSource(file), || false);
    let mut buffer = [0xff; CHUNK + 1];
    let mut output = Vec::new();
    loop {
        let count = reader.read(&mut buffer).unwrap();
        if count == 0 {
            break;
        }
        output.extend_from_slice(&buffer[..count]);
    }

    assert_eq!(output.len(), IMAGE_BYTES + CHUNK);
    assert_eq!(output[IMAGE_BYTES - 1], 0xa5);
    assert_eq!(output[IMAGE_BYTES..], [0; CHUNK]);
    assert_eq!(blake3::hash(&output), blake3::hash(&expected));
    assert_eq!(output, expected);
    for _ in 0..2 {
        assert_eq!(reader.read(&mut buffer).unwrap(), 0);
    }
}
