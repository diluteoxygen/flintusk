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

fn protective_iso() -> Vec<u8> {
    let mut bytes = fixture();
    bytes.resize(128 * 512, 0);
    partition(&mut bytes, 1, 127);
    bytes[446] = 0;
    bytes[450] = 0xee;
    bytes
}

#[test]
fn protective_mbr_without_gpt_is_invalid() {
    let bytes = protective_iso();
    assert_eq!(
        detect_iso(&mut file(&bytes)).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
}

fn gpt_checksum(header: &mut [u8]) {
    header[16..20].fill(0);
    let checksum = crc32fast::hash(&header[..92]);
    header[16..20].copy_from_slice(&checksum.to_le_bytes());
}

fn gpt_iso() -> Vec<u8> {
    let mut bytes = protective_iso();
    let mut table = [0; 128 * 128];
    table[..16].fill(1);
    table[16..32].fill(2);
    table[32..40].copy_from_slice(&34u64.to_le_bytes());
    table[40..48].copy_from_slice(&94u64.to_le_bytes());
    bytes[2 * 512..34 * 512].copy_from_slice(&table);
    bytes[95 * 512..127 * 512].copy_from_slice(&table);

    let mut header = [0; 512];
    header[..8].copy_from_slice(b"EFI PART");
    header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    header[12..16].copy_from_slice(&92u32.to_le_bytes());
    header[24..32].copy_from_slice(&1u64.to_le_bytes());
    header[32..40].copy_from_slice(&127u64.to_le_bytes());
    header[40..48].copy_from_slice(&34u64.to_le_bytes());
    header[48..56].copy_from_slice(&94u64.to_le_bytes());
    header[56..72].fill(3);
    header[72..80].copy_from_slice(&2u64.to_le_bytes());
    header[80..84].copy_from_slice(&128u32.to_le_bytes());
    header[84..88].copy_from_slice(&128u32.to_le_bytes());
    header[88..92].copy_from_slice(&crc32fast::hash(&table).to_le_bytes());
    gpt_checksum(&mut header);
    bytes[512..1024].copy_from_slice(&header);
    header[24..32].copy_from_slice(&127u64.to_le_bytes());
    header[32..40].copy_from_slice(&1u64.to_le_bytes());
    header[72..80].copy_from_slice(&95u64.to_le_bytes());
    gpt_checksum(&mut header);
    bytes[127 * 512..].copy_from_slice(&header);
    bytes
}

#[test]
fn protective_mbr_with_gpt_is_hybrid() {
    assert_eq!(
        detect_iso(&mut file(&gpt_iso())).unwrap(),
        IsoLayout::Hybrid
    );
}

#[test]
fn corrupt_gpt_is_invalid() {
    use std::io::ErrorKind::InvalidData;
    let valid = gpt_iso();
    for offset in [512, 512 + 16, 2 * 512] {
        let mut bytes = valid.clone();
        bytes[offset] ^= 1;
        assert_eq!(
            detect_iso(&mut file(&bytes)).unwrap_err().kind(),
            InvalidData
        );
    }
    for (offset, value) in [(24, 2), (32, 128), (40, 33), (48, 127), (72, u64::MAX)] {
        let mut bytes = valid.clone();
        bytes[512 + offset..512 + offset + 8].copy_from_slice(&value.to_le_bytes());
        gpt_checksum(&mut bytes[512..1024]);
        assert_eq!(
            detect_iso(&mut file(&bytes)).unwrap_err().kind(),
            InvalidData
        );
    }
}

#[test]
fn detection_preserves_position() {
    use std::io::ErrorKind::InvalidData;
    let mut mbr_hybrid = fixture();
    partition(&mut mbr_hybrid, 0, 80);
    let mut bad_descriptor = fixture();
    bad_descriptor[17 * SECTOR + 1] = 0;
    let mut corrupt_gpt = gpt_iso();
    corrupt_gpt[512 + 16] ^= 1;
    for (bytes, expected) in [
        (fixture(), Ok(IsoLayout::Plain)),
        (mbr_hybrid, Ok(IsoLayout::Hybrid)),
        (gpt_iso(), Ok(IsoLayout::Hybrid)),
        (b"tiny".to_vec(), Ok(IsoLayout::NotIso)),
        (vec![0; 20 * SECTOR], Ok(IsoLayout::NotIso)),
        (bad_descriptor, Err(InvalidData)),
        (protective_iso(), Err(InvalidData)),
        (corrupt_gpt, Err(InvalidData)),
    ] {
        let mut source = file(&bytes);
        for position in [1, 123, bytes.len() as u64 + 1] {
            source.seek(SeekFrom::Start(position)).unwrap();
            assert_eq!(detect_iso(&mut source).map_err(|err| err.kind()), expected);
            assert_eq!(source.stream_position().unwrap(), position);
        }
    }
}
