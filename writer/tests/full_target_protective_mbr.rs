use std::fs::File;
use std::io::{ErrorKind, Seek, SeekFrom, Write};

use flintusk_writer::FullTargetPlan;

const IMAGE_BYTES: u64 = 20 * 2048;
const CAPACITY: u64 = 64 * 1024;
const POSITION: u64 = 123;

fn hybrid() -> File {
    let mut bytes = vec![0; IMAGE_BYTES as usize];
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

    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&bytes).unwrap();
    file.seek(SeekFrom::Start(POSITION)).unwrap();
    file
}

#[test]
fn unmarked_hybrid_allows_expansion() {
    let mut file = hybrid();
    let plan = FullTargetPlan::new(&mut file, CAPACITY, 4096).unwrap();
    assert_eq!(file.stream_position().unwrap(), POSITION);
    assert_eq!(plan.source_bytes(), IMAGE_BYTES);
    assert_eq!(plan.zero_fill_bytes(), CAPACITY - IMAGE_BYTES);
    assert_eq!(plan.target_bytes(), CAPACITY);
}

fn check_protective_slot(slot: u64) {
    let mut file = hybrid();
    file.seek(SeekFrom::Start(450 + 16 * slot)).unwrap();
    file.write_all(&[0xee]).unwrap();
    file.seek(SeekFrom::Start(POSITION)).unwrap();

    let result = FullTargetPlan::new(&mut file, CAPACITY, 4096);
    assert_eq!(file.stream_position().unwrap(), POSITION);
    let error = result.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert_eq!(error.to_string(), "GPT requires an exact target size");

    let exact = FullTargetPlan::new(&mut file, IMAGE_BYTES, 4096).unwrap();
    assert_eq!(file.stream_position().unwrap(), POSITION);
    assert_eq!(exact.source_bytes(), IMAGE_BYTES);
    assert_eq!(exact.zero_fill_bytes(), 0);
    assert_eq!(exact.target_bytes(), IMAGE_BYTES);
}

#[test]
fn protective_type_in_first_slot_requires_exact_capacity() {
    check_protective_slot(0);
}

#[test]
fn protective_type_in_second_slot_requires_exact_capacity() {
    check_protective_slot(1);
}

#[test]
fn protective_type_in_third_slot_requires_exact_capacity() {
    check_protective_slot(2);
}

#[test]
fn protective_type_in_fourth_slot_requires_exact_capacity() {
    check_protective_slot(3);
}
