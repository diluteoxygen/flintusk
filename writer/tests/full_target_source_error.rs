use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, Write};

use flintusk_writer::FullTargetPlan;

fn hybrid_image() -> Vec<u8> {
    let mut image = vec![0; 20 * 2048];
    image[450] = 0x17;
    image[458] = 80;
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    let primary = &mut image[16 * 2048..];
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
    *image.last_mut().unwrap() = 0xa5;
    image
}

struct FailAtEof {
    file: File,
    failed: bool,
}

impl Read for FailAtEof {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        assert!(!self.failed, "source read after EOF probe failure");
        let count = self.file.read(buffer)?;
        if count == 0 && !buffer.is_empty() {
            self.failed = true;
            return Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "injected EOF probe failure",
            ));
        }
        Ok(count)
    }
}

fn fixture(image: &[u8], padding: usize) -> (File, FullTargetPlan) {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(image).unwrap();
    file.rewind().unwrap();
    let capacity = image.len() + padding;
    let plan = FullTargetPlan::new(&mut file, capacity as u64, 4096).unwrap();
    (file, plan)
}

#[test]
fn eof_probe_error_prevents_final_chunk_and_padding() {
    let image = hybrid_image();
    for padding in [0, 4096] {
        let (file, plan) = fixture(&image, padding);
        let source = FailAtEof {
            file,
            failed: false,
        };
        let mut reader = plan.reader(source, || false);
        let mut prefix = vec![0; image.len() - 4096];
        reader.read_exact(&mut prefix).unwrap();
        assert_eq!(prefix, image[..prefix.len()]);

        let mut final_chunk = vec![0; 4096 + padding];
        let error = reader.read(&mut final_chunk).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
        assert_eq!(error.to_string(), "injected EOF probe failure");
        for _ in 0..2 {
            assert!(reader.read(&mut final_chunk).is_err());
        }
    }
}

#[test]
fn clean_eof_returns_exact_image_and_zero_padding() {
    let image = hybrid_image();
    for padding in [0, 4096] {
        let (file, plan) = fixture(&image, padding);
        let mut reader = plan.reader(file, || false);
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert_eq!(output.len(), image.len() + padding);
        assert_eq!(&output[..image.len()], image);
        assert_eq!(&output[image.len()..], vec![0; padding]);
    }
}
