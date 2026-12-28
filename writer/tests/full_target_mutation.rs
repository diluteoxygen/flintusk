use std::io::{self, Read, Seek, SeekFrom, Write};

use flintusk_writer::FullTargetPlan;

const CAPACITY: usize = 112 * 1024;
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
fn same_length_mutation_changes_full_target_digest_with_intact_padding() {
    let mut image = hybrid();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&image).unwrap();
    file.rewind().unwrap();

    let plan = FullTargetPlan::new(&mut file, CAPACITY as u64, 4096).unwrap();
    assert_eq!(plan.zero_fill_bytes(), 72 * 1024);
    let mut hash = blake3::Hasher::new();
    io::copy(&mut file, &mut hash).unwrap();
    plan.hash_zero_fill(&mut hash, || false).unwrap();
    let preflight = hash.finalize();

    file.rewind().unwrap();
    let mut control = Vec::new();
    plan.reader(&mut file, || false)
        .read_to_end(&mut control)
        .unwrap();
    assert_eq!(control.len(), CAPACITY);
    assert_eq!(control[..IMAGE_BYTES], image);
    assert!(control[IMAGE_BYTES..].iter().all(|&byte| byte == 0));
    assert_eq!(blake3::hash(&control), preflight);

    file.seek(SeekFrom::End(-1)).unwrap();
    file.write_all(&[0x5a]).unwrap();
    assert_eq!(file.metadata().unwrap().len(), IMAGE_BYTES as u64);
    file.rewind().unwrap();

    let mut changed = Vec::new();
    plan.reader(file, || false)
        .read_to_end(&mut changed)
        .unwrap();
    assert_eq!(changed.len(), CAPACITY);
    *image.last_mut().unwrap() = 0x5a;
    assert_eq!(changed[..IMAGE_BYTES], image);
    assert_eq!(changed[IMAGE_BYTES..], control[IMAGE_BYTES..]);
    assert_ne!(blake3::hash(&changed), preflight);
}
