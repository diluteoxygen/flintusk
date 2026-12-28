use std::io::{ErrorKind, Read, Seek, Write};

use flintusk_writer::FullTargetPlan;

const CHUNK: usize = 64 * 1024;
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

#[test]
fn streams_and_cancels_zero_fill_above_four_gib() {
    const CAPACITY: u64 = (1 << 32) + 96 * 1024;
    let image = hybrid();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&image).unwrap();
    file.rewind().unwrap();

    let plan = FullTargetPlan::new(&mut file, CAPACITY, 4096).unwrap();
    assert_eq!(plan.source_bytes(), 40 * 1024);
    assert_eq!(plan.zero_fill_bytes(), (1_u64 << 32) + 56 * 1024);
    assert_eq!(plan.target_bytes(), CAPACITY);

    let mut hash = blake3::Hasher::new();
    hash.update(&image);
    let mut checks = 0;
    let error = plan
        .hash_zero_fill(&mut hash, || {
            checks += 1;
            checks > 2
        })
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    assert_eq!(checks, 3);
    assert_eq!(hash.finalize(), blake3::hash(&image));

    let mut reader = plan.reader(file, || false);
    let mut buffer = vec![0xff; 2 * CHUNK];
    assert_eq!(reader.read(&mut buffer).unwrap(), CHUNK);
    assert_eq!(&buffer[..IMAGE_BYTES], image);
    assert!(buffer[IMAGE_BYTES..CHUNK].iter().all(|&byte| byte == 0));

    buffer.fill(0xff);
    assert_eq!(reader.read(&mut buffer).unwrap(), CHUNK);
    assert!(buffer[..CHUNK].iter().all(|&byte| byte == 0));
}
