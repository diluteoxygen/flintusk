use flintusk_image::{IsoLayout, detect_iso};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};

const SECTOR: usize = 2048;

fn fixture() -> Vec<u8> {
    let mut bytes = vec![0; 20 * SECTOR];
    bytes[16 * SECTOR..16 * SECTOR + 7].copy_from_slice(b"\x01CD001\x01");
    bytes[17 * SECTOR..17 * SECTOR + 7].copy_from_slice(b"\xffCD001\x01");
    bytes
}

fn file(bytes: &[u8]) -> File {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(bytes).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file
}

#[test]
fn plain_iso() {
    assert_eq!(detect_iso(&mut file(&fixture())).unwrap(), IsoLayout::Plain);
}

fn signature(bytes: &mut [u8]) {
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
}

fn partition(bytes: &mut [u8], start: u32, count: u32) {
    signature(bytes);
    bytes[446] = 0x80;
    bytes[450] = 0x17;
    bytes[454..458].copy_from_slice(&start.to_le_bytes());
    bytes[458..462].copy_from_slice(&count.to_le_bytes());
}

#[test]
fn hybrid_iso() {
    let mut bytes = fixture();
    partition(&mut bytes, 0, 80);
    assert_eq!(detect_iso(&mut file(&bytes)).unwrap(), IsoLayout::Hybrid);
}

#[test]
fn signature_only_mbr_is_plain() {
    let mut bytes = fixture();
    signature(&mut bytes);
    assert_eq!(detect_iso(&mut file(&bytes)).unwrap(), IsoLayout::Plain);
}

#[test]
fn non_iso() {
    let mut bytes = vec![0; 20 * SECTOR];
    partition(&mut bytes, 1, 79);
    assert_eq!(detect_iso(&mut file(&bytes)).unwrap(), IsoLayout::NotIso);
    assert_eq!(detect_iso(&mut file(b"tiny")).unwrap(), IsoLayout::NotIso);
}

#[test]
fn malformed_descriptors() {
    use std::io::ErrorKind::InvalidData;
    let bytes = fixture();
    for end in [16 * SECTOR + 6, 17 * SECTOR, 18 * SECTOR - 1] {
        assert_eq!(
            detect_iso(&mut file(&bytes[..end])).unwrap_err().kind(),
            InvalidData
        );
    }
    for (offset, value) in [
        (16 * SECTOR + 6, 2),
        (16 * SECTOR, 4),
        (16 * SECTOR, 0),
        (17 * SECTOR + 1, 0),
    ] {
        let mut corrupt = bytes.clone();
        corrupt[offset] = value;
        assert_eq!(
            detect_iso(&mut file(&corrupt)).unwrap_err().kind(),
            InvalidData
        );
    }
}

#[test]
fn malformed_partitions() {
    use std::io::ErrorKind::InvalidData;
    for (start, count) in [(0, 81), (80, 1), (u32::MAX, u32::MAX), (1, 0)] {
        let mut bytes = fixture();
        partition(&mut bytes, start, count);
        assert_eq!(
            detect_iso(&mut file(&bytes)).unwrap_err().kind(),
            InvalidData
        );
    }
}
