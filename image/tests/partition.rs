use flintusk_image::build_mbr;
use std::io::{ErrorKind, Read, Seek, Write};

const SECTOR: u64 = 512;
const START: u64 = 2048;
const MAX_SECTORS: u64 = u32::MAX as u64 + 1;

fn fixture(capacity: u64) -> [u8; 512] {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&build_mbr(capacity).unwrap()).unwrap();
    file.rewind().unwrap();
    let mut sector = [0; 512];
    file.read_exact(&mut sector).unwrap();
    sector
}

fn assert_layout(sectors: u64) {
    let mbr = fixture(sectors * SECTOR);
    assert_eq!(&mbr[..446], &[0; 446]);
    assert_eq!(
        &mbr[446..454],
        &[0, 0xfe, 0xff, 0xff, 0x0c, 0xfe, 0xff, 0xff]
    );
    assert_eq!(&mbr[454..458], &(START as u32).to_le_bytes());
    assert_eq!(&mbr[458..462], &((sectors - START) as u32).to_le_bytes());
    assert_eq!(&mbr[462..510], &[0; 48]);
    assert_eq!(&mbr[510..], &[0x55, 0xaa]);
}

#[test]
fn fat32_lba_partition() {
    assert_layout(128 * 1024 * 1024 / SECTOR);
}

#[test]
fn smallest_and_largest_layouts() {
    assert_layout(START + 1);
    assert_layout(MAX_SECTORS);
}

#[test]
fn invalid_capacities() {
    for capacity in [
        0,
        SECTOR,
        (START - 1) * SECTOR,
        START * SECTOR,
        (START + 1) * SECTOR - 1,
        (START + 1) * SECTOR + 1,
        (MAX_SECTORS + 1) * SECTOR,
        (MAX_SECTORS + START) * SECTOR,
        u64::MAX,
    ] {
        assert_eq!(
            build_mbr(capacity).unwrap_err().kind(),
            ErrorKind::InvalidInput,
            "capacity {capacity}"
        );
    }
}
