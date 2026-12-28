use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read, Seek, Write};

use flintusk_writer::FullTargetPlan;

const CHUNK: usize = 4096;

fn hybrid() -> Vec<u8> {
    let mut bytes = vec![0; 20 * 2048];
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

struct CancelAtEnd<'a> {
    file: File,
    remaining: usize,
    cancelled: &'a Cell<bool>,
}

impl Read for CancelAtEnd<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        assert_ne!(self.remaining, 0, "source read after the last byte");
        let count = self.file.read(buffer)?;
        self.remaining -= count;
        if self.remaining == 0 {
            self.cancelled.set(true);
        }
        Ok(count)
    }
}

fn fixture(image: &[u8], padding: usize) -> (File, FullTargetPlan) {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(image).unwrap();
    file.rewind().unwrap();
    let plan =
        FullTargetPlan::new(&mut file, (image.len() + padding) as u64, CHUNK as u32).unwrap();
    (file, plan)
}

#[test]
fn cancellation_before_eof_probe_withholds_final_chunk_and_padding() {
    let image = hybrid();
    for padding in [0, CHUNK] {
        let (file, plan) = fixture(&image, padding);
        let cancelled = Cell::new(false);
        let source = CancelAtEnd {
            file,
            remaining: image.len(),
            cancelled: &cancelled,
        };
        let mut reader = plan.reader(source, || cancelled.get());
        let mut prefix = vec![0; image.len() - CHUNK];
        reader.read_exact(&mut prefix).unwrap();
        assert_eq!(prefix, image[..prefix.len()]);
        assert!(!cancelled.get());

        let mut final_chunk = vec![0xff; CHUNK + padding];
        let error = reader.read(&mut final_chunk).unwrap_err();
        assert!(cancelled.get());
        assert_eq!(error.to_string(), "cancelled");

        cancelled.set(false);
        for _ in 0..2 {
            assert!(reader.read(&mut final_chunk).is_err());
        }
    }
}

struct CancelAtEof<'a> {
    file: File,
    eof: &'a Cell<bool>,
}

impl Read for CancelAtEof<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        assert!(!self.eof.get(), "source read after EOF");
        assert!(!buffer.is_empty());
        let count = self.file.read(buffer)?;
        if count == 0 {
            self.eof.set(true);
        }
        Ok(count)
    }
}

#[test]
fn cancellation_at_eof_withholds_mixed_source_and_padding_read() {
    let image = hybrid();
    let (file, plan) = fixture(&image, CHUNK);
    let eof = Cell::new(false);
    let source = CancelAtEof { file, eof: &eof };
    let enabled = Cell::new(true);
    let mut reader = plan.reader(source, || enabled.get() && eof.get());
    let mut prefix = vec![0; image.len() - CHUNK];
    reader.read_exact(&mut prefix).unwrap();
    assert_eq!(prefix, image[..prefix.len()]);
    assert!(!eof.get());

    let mut final_chunk = vec![0xff; 2 * CHUNK];
    let error = reader.read(&mut final_chunk).unwrap_err();
    assert!(eof.get());
    assert_eq!(error.to_string(), "cancelled");

    enabled.set(false);
    for _ in 0..2 {
        assert!(reader.read(&mut final_chunk).is_err());
    }

    let (file, plan) = fixture(&image, CHUNK);
    let mut control = plan.reader(file, || false);
    control.read_exact(&mut prefix).unwrap();
    final_chunk.fill(0xff);
    assert_eq!(control.read(&mut final_chunk).unwrap(), 2 * CHUNK);
    assert_eq!(control.read(&mut [0]).unwrap(), 0);
    prefix.extend(final_chunk);
    let mut expected = image.clone();
    expected.resize(image.len() + CHUNK, 0);
    assert_eq!(prefix, expected);
}

#[test]
fn uncancelled_reader_returns_every_source_byte_and_zero_padding() {
    let image = hybrid();
    for padding in [0, CHUNK] {
        let (file, plan) = fixture(&image, padding);
        let mut reader = plan.reader(file, || false);
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        let mut expected = image.clone();
        expected.resize(image.len() + padding, 0);
        assert_eq!(output, expected);
    }
}
