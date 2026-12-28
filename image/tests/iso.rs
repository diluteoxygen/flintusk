#[path = "support/virtual_file.rs"]
mod virtual_file;

use flintusk_image::{IsoLayout, detect_iso};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use virtual_file::VirtualFile;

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

#[test]
fn redundant_primary_descriptors_must_agree() {
    let mut bytes = fixture();
    bytes.copy_within(16 * SECTOR..18 * SECTOR, 17 * SECTOR);
    let mut source = std::io::Cursor::new(bytes);
    source.set_position(37);
    assert_eq!(detect_iso(&mut source).unwrap(), IsoLayout::Plain);
    assert_eq!(source.position(), 37);

    source.get_mut()[17 * SECTOR + 40] ^= 1;
    assert_eq!(
        detect_iso(&mut source).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(source.position(), 37);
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
fn detection_requires_matching_volume_space_sizes() {
    for layout in [IsoLayout::Hybrid, IsoLayout::Plain] {
        let mut bytes = fixture();
        if layout == IsoLayout::Hybrid {
            partition(&mut bytes, 0, 80);
        }
        let field = &mut bytes[16 * SECTOR + 80..16 * SECTOR + 88];
        both32(field, 20);
        let mut source = file(&bytes);
        source.seek(SeekFrom::Start(37)).unwrap();
        assert_eq!(detect_iso(&mut source).unwrap(), layout);
        assert_eq!(source.stream_position().unwrap(), 37);

        source
            .seek(SeekFrom::Start(16 * SECTOR as u64 + 84))
            .unwrap();
        source.write_all(&19u32.to_be_bytes()).unwrap();
        source.seek(SeekFrom::Start(37)).unwrap();
        let result = detect_iso(&mut source);
        assert_eq!(source.stream_position().unwrap(), 37);
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    }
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
fn gpt_signature_requires_protective_mbr_entry() {
    let mut bytes = gpt_iso();
    bytes[450] = 0x17;
    let mut corrupt = bytes.clone();
    corrupt[512 + 16] ^= 1;
    for image in [bytes, corrupt] {
        assert_eq!(
            detect_iso(&mut file(&image)).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}

#[test]
fn corrupt_gpt_is_invalid() {
    use std::io::ErrorKind::InvalidData;
    let valid = gpt_iso();
    for offset in [512, 512 + 16, 2 * 512, 95 * 512, 127 * 512 + 16] {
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
fn hybrid_requires_matching_backup_and_in_range_partitions_even_with_valid_crcs() {
    for fault in 0..4 {
        let mut bytes = gpt_iso();
        let backup = 127 * 512;
        match fault {
            0 => bytes[backup + 56] ^= 1,
            1 => bytes[backup + 72] = 2,
            2 => bytes[458] -= 1,
            _ => {
                for (table, header) in [(2 * 512, 512), (95 * 512, backup)] {
                    bytes[table + 40] = 95; // Partition consumes the backup array.
                    let crc = crc32fast::hash(&bytes[table..table + 32 * 512]);
                    bytes[header + 88..header + 92].copy_from_slice(&crc.to_le_bytes());
                }
            }
        }
        gpt_checksum(&mut bytes[512..1024]);
        gpt_checksum(&mut bytes[backup..]);
        let mut source = std::io::Cursor::new(bytes);
        source.set_position(23);
        assert_eq!(
            detect_iso(&mut source).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(source.position(), 23);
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

fn both32(field: &mut [u8], value: u32) {
    field[..4].copy_from_slice(&value.to_le_bytes());
    field[4..8].copy_from_slice(&value.to_be_bytes());
}

fn both16(field: &mut [u8], value: u16) {
    field[..2].copy_from_slice(&value.to_le_bytes());
    field[2..4].copy_from_slice(&value.to_be_bytes());
}

fn record(name: &[u8], block: u32, size: u32, flags: u8) -> Vec<u8> {
    let len = 33 + name.len() + usize::from(name.len().is_multiple_of(2));
    let mut bytes = vec![0; len];
    bytes[0] = len as u8;
    both32(&mut bytes[2..10], block);
    both32(&mut bytes[10..18], size);
    bytes[25] = flags;
    both16(&mut bytes[28..32], 1);
    bytes[32] = name.len() as u8;
    bytes[33..33 + name.len()].copy_from_slice(name);
    bytes
}

fn root_fixture() -> Vec<u8> {
    let mut bytes = fixture();
    bytes.resize(24 * SECTOR, 0);
    let pvd = &mut bytes[16 * SECTOR..17 * SECTOR];
    both32(&mut pvd[80..88], 24);
    both16(&mut pvd[120..124], 1);
    both16(&mut pvd[124..128], 1);
    both16(&mut pvd[128..132], SECTOR as u16);
    pvd[156..190].copy_from_slice(&record(&[0], 18, 4096, 2));
    let mut offset = 18 * SECTOR;
    for entry in [
        record(&[0], 18, 4096, 2),
        record(&[1], 18, 4096, 2),
        record(b"BOOT", 20, 2048, 2),
        record(b"README.TXT;1", 21, 13, 0),
    ] {
        bytes[offset..offset + entry.len()].copy_from_slice(&entry);
        offset += entry.len();
    }
    let entry = record(b"INSTALL.WIM;1", 22, 4096, 0);
    bytes[19 * SECTOR..19 * SECTOR + entry.len()].copy_from_slice(&entry);
    bytes
}

#[test]
fn root_entries_preserve_names_offsets_and_position() {
    use flintusk_image::{IsoEntry, read_iso_root};
    let bytes = root_fixture();
    let mut source = file(&bytes);
    source.seek(SeekFrom::Start(123)).unwrap();
    assert_eq!(
        read_iso_root(&mut source).unwrap(),
        [
            IsoEntry {
                name: "BOOT".into(),
                offset_bytes: 20 * 2048,
                size_bytes: 2048,
                is_dir: true
            },
            IsoEntry {
                name: "README.TXT;1".into(),
                offset_bytes: 21 * 2048,
                size_bytes: 13,
                is_dir: false
            },
            IsoEntry {
                name: "INSTALL.WIM;1".into(),
                offset_bytes: 22 * 2048,
                size_bytes: 4096,
                is_dir: false
            },
        ]
    );
    assert_eq!(source.stream_position().unwrap(), 123);
    assert_eq!(detect_iso(&mut source).unwrap(), IsoLayout::Plain);
}

#[test]
fn invalid_root_records_preserve_position() {
    use flintusk_image::read_iso_root;
    use std::io::ErrorKind::InvalidData;
    let root = 18 * SECTOR;
    let pvd = 16 * SECTOR;
    let valid = root_fixture();
    let mut cases = vec![
        valid[..valid.len() - 1].to_vec(),
        fixture(),
        b"tiny".to_vec(),
    ];
    for (offset, value) in [
        (root + 68, 1),
        (root + 68, 37),
        (root + 68 + 32, 250),
        (root + 68 + 6, 1),
        (root + 68 + 32, 0),
        (root + 200, 1),
        (pvd + 156, 33),
        (pvd + 166, 1),
        (19 * SECTOR + 25, 128),
    ] {
        let mut bytes = valid.clone();
        bytes[offset] = value;
        cases.push(bytes);
    }
    let mut beyond = valid.clone();
    both32(&mut beyond[19 * SECTOR + 2..19 * SECTOR + 10], 23);
    cases.push(beyond);
    let mut truncated = valid.clone();
    both32(&mut truncated[pvd + 166..pvd + 174], 69);
    cases.push(truncated);
    let mut outside_root = valid.clone();
    both32(&mut outside_root[pvd + 158..pvd + 166], 23);
    cases.push(outside_root);
    let mut outside_volume = valid.clone();
    both32(&mut outside_volume[pvd + 80..pvd + 88], 23);
    cases.push(outside_volume);
    for bytes in cases {
        let mut source = file(&bytes);
        source.seek(SeekFrom::Start(123)).unwrap();
        assert_eq!(read_iso_root(&mut source).unwrap_err().kind(), InvalidData);
        assert_eq!(source.stream_position().unwrap(), 123);
    }
}

#[test]
fn empty_root_directory() {
    let mut bytes = root_fixture();
    bytes[18 * SECTOR + 68..20 * SECTOR].fill(0);
    assert!(
        flintusk_image::read_iso_root(&mut file(&bytes))
            .unwrap()
            .is_empty()
    );
}

const MAX_ROOT_BYTES: usize = 16 * 1024 * 1024;
const MAX_ROOT_ENTRIES: usize = 100_000;

fn sized_root(size: usize) -> Vec<u8> {
    let mut bytes = root_fixture();
    bytes.resize(18 * SECTOR + size.div_ceil(SECTOR) * SECTOR, 0);
    bytes[18 * SECTOR..].fill(0);
    let sectors = (bytes.len() / SECTOR) as u32;
    let pvd = &mut bytes[16 * SECTOR..17 * SECTOR];
    both32(&mut pvd[80..88], sectors);
    pvd[156..190].copy_from_slice(&record(&[0], 18, size as u32, 2));
    for (index, name) in [[0], [1]].iter().enumerate() {
        let offset = 18 * SECTOR + index * 34;
        bytes[offset..offset + 34].copy_from_slice(&record(name, 18, size as u32, 2));
    }
    bytes
}

fn root_result(bytes: &[u8]) -> std::io::Result<Vec<flintusk_image::IsoEntry>> {
    let mut source = file(bytes);
    source.seek(SeekFrom::Start(123)).unwrap();
    let result = flintusk_image::read_iso_root(&mut source);
    assert_eq!(source.stream_position().unwrap(), 123);
    result
}

#[test]
fn root_byte_limit() {
    assert!(root_result(&sized_root(MAX_ROOT_BYTES)).unwrap().is_empty());
    assert_eq!(
        root_result(&sized_root(MAX_ROOT_BYTES + 1))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData
    );
}

fn populated_root(count: usize) -> Vec<u8> {
    let size = (count + 2).div_ceil(SECTOR / 40) * SECTOR;
    let mut bytes = sized_root(size);
    let mut offset = 18 * SECTOR + 68;
    for index in 0..count {
        let name = format!("{index:06}");
        let entry = record(name.as_bytes(), 18, 0, 0);
        let sector_remaining = SECTOR - offset % SECTOR;
        if sector_remaining < entry.len() {
            offset += sector_remaining;
        }
        bytes[offset..offset + entry.len()].copy_from_slice(&entry);
        offset += entry.len();
    }
    bytes
}

#[test]
fn root_entry_limit() {
    let entries = root_result(&populated_root(MAX_ROOT_ENTRIES)).unwrap();
    assert_eq!(entries.len(), MAX_ROOT_ENTRIES);
    assert_eq!(entries.last().unwrap().name, "099999");
    assert_eq!(
        root_result(&populated_root(MAX_ROOT_ENTRIES + 1))
            .map(|entries| entries.len())
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData
    );
}

#[test]
fn unsafe_root_identifiers() {
    let names: &[&[u8]] = &[b".", b"..", b"/", b"\\", b"A/B", b"A\\B"];
    let results: Vec<_> = names
        .iter()
        .map(|name| {
            let mut bytes = sized_root(SECTOR);
            let entry = record(name, 18, 0, 0);
            let offset = 18 * SECTOR + 68;
            bytes[offset..offset + entry.len()].copy_from_slice(&entry);
            root_result(&bytes)
                .map(|entries| entries.len())
                .map_err(|err| err.kind())
        })
        .collect();
    assert_eq!(
        results,
        vec![Err(std::io::ErrorKind::InvalidData); names.len()]
    );
}

fn nested_fixture() -> Vec<u8> {
    let mut bytes = root_fixture();
    bytes[18 * SECTOR + 68..19 * SECTOR].fill(0);
    for (block, records) in [
        (18, vec![record(b"EFI", 20, 2048, 2)]),
        (
            20,
            vec![
                record(&[0], 20, 2048, 2),
                record(&[1], 18, 4096, 2),
                record(b"BOOT", 21, 2048, 2),
                record(b"EMPTY", 22, 2048, 2),
            ],
        ),
        (
            21,
            vec![
                record(&[0], 21, 2048, 2),
                record(&[1], 20, 2048, 2),
                record(b"BOOTX64.EFI;1", 23, 12, 0),
            ],
        ),
        (
            22,
            vec![record(&[0], 22, 2048, 2), record(&[1], 20, 2048, 2)],
        ),
    ] {
        let mut offset = block * SECTOR + if block == 18 { 68 } else { 0 };
        for entry in records {
            bytes[offset..offset + entry.len()].copy_from_slice(&entry);
            offset += entry.len();
        }
    }
    bytes
}

#[test]
fn nested_directories_and_position() {
    use flintusk_image::{IsoEntry, read_iso_directory, read_iso_root};
    let mut source = file(&nested_fixture());
    source.seek(SeekFrom::Start(123)).unwrap();
    let root = read_iso_root(&mut source).unwrap();
    assert_eq!(root[0].name, "EFI");
    let efi = read_iso_directory(&mut source, &root[0]).unwrap();
    assert_eq!(source.stream_position().unwrap(), 123);
    assert_eq!(
        efi.iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["BOOT", "EMPTY"]
    );
    let boot = read_iso_directory(&mut source, &efi[0]).unwrap();
    assert_eq!(
        boot,
        [IsoEntry {
            name: "BOOTX64.EFI;1".into(),
            offset_bytes: 23 * 2048,
            size_bytes: 12,
            is_dir: false,
        }]
    );
    assert!(read_iso_directory(&mut source, &efi[1]).unwrap().is_empty());
    assert_eq!(source.stream_position().unwrap(), 123);
    assert!(read_iso_directory(&mut source, &boot[0]).is_err());
    assert_eq!(source.stream_position().unwrap(), 123);
}

#[test]
fn invalid_subdirectory_records_preserve_position() {
    use flintusk_image::{read_iso_directory, read_iso_root};
    use std::io::ErrorKind::InvalidData;
    let valid = nested_fixture();
    let offset = 20 * SECTOR + 68;
    let mut cases = Vec::new();
    for (relative, value) in [(0, 1), (0, 255), (6, 1), (32, 0), (32, 255), (25, 128)] {
        let mut bytes = valid.clone();
        bytes[offset + relative] = value;
        cases.push(bytes);
    }
    let mut beyond = valid.clone();
    both32(&mut beyond[offset + 2..offset + 10], 24);
    cases.push(beyond);
    for name in [b".".as_slice(), b"..", b"A/B", b"A\\B", b"/", b"\\"] {
        let mut bytes = valid.clone();
        bytes[offset..21 * SECTOR].fill(0);
        let entry = record(name, 21, 2048, 2);
        bytes[offset..offset + entry.len()].copy_from_slice(&entry);
        cases.push(bytes);
    }
    for bytes in cases {
        let mut source = file(&bytes);
        let root = read_iso_root(&mut source).unwrap();
        source.seek(SeekFrom::Start(123)).unwrap();
        assert_eq!(
            read_iso_directory(&mut source, &root[0])
                .unwrap_err()
                .kind(),
            InvalidData
        );
        assert_eq!(source.stream_position().unwrap(), 123);
    }
}

#[test]
fn invalid_subdirectory_extent_preserves_position() {
    use flintusk_image::{read_iso_directory, read_iso_root};
    let mut source = file(&nested_fixture());
    let root = read_iso_root(&mut source).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();
    for (offset, size) in [
        (24 * 2048, 2048),
        (20 * 2048 + 1, 2048),
        (u64::MAX, 2048),
        (20 * 2048, u64::MAX),
        (20 * 2048, 0),
    ] {
        let mut entry = root[0].clone();
        entry.offset_bytes = offset;
        entry.size_bytes = size;
        assert!(read_iso_directory(&mut source, &entry).is_err());
        assert_eq!(source.stream_position().unwrap(), 123);
    }
}

#[test]
fn subdirectory_limits() {
    use flintusk_image::{IsoEntry, read_iso_directory};
    let read = |bytes: Vec<u8>, size: usize| {
        let mut source = file(&bytes);
        let entry = IsoEntry {
            name: "SUB".into(),
            offset_bytes: 18 * 2048,
            size_bytes: size as u64,
            is_dir: true,
        };
        source.seek(SeekFrom::Start(123)).unwrap();
        let result = read_iso_directory(&mut source, &entry);
        assert_eq!(source.stream_position().unwrap(), 123);
        result
    };
    assert!(
        read(sized_root(MAX_ROOT_BYTES), MAX_ROOT_BYTES)
            .unwrap()
            .is_empty()
    );
    assert!(read(sized_root(MAX_ROOT_BYTES + 1), MAX_ROOT_BYTES + 1).is_err());
    for count in [MAX_ROOT_ENTRIES, MAX_ROOT_ENTRIES + 1] {
        let bytes = populated_root(count);
        let size = bytes.len() - 18 * SECTOR;
        let result = read(bytes, size);
        if count == MAX_ROOT_ENTRIES {
            assert_eq!(result.unwrap().len(), count);
        } else {
            assert!(result.is_err());
        }
    }
}

fn content_fixture() -> Vec<u8> {
    let mut bytes = root_fixture();
    bytes[21 * SECTOR..21 * SECTOR + 13].copy_from_slice(b"hello, world!");
    bytes[21 * SECTOR + 13..22 * SECTOR].fill(0xee);
    bytes[22 * SECTOR..].fill(0xff);
    bytes.resize(25 * SECTOR, 0xaa);
    both32(&mut bytes[16 * SECTOR + 80..16 * SECTOR + 88], 25);
    let mut offset = 19 * SECTOR + record(b"INSTALL.WIM;1", 22, 4096, 0).len();
    for entry in [
        record(b"NEXT.TXT;1", 24, 16, 0),
        record(b"EMPTY.TXT;1", 25, 0, 0),
    ] {
        bytes[offset..offset + entry.len()].copy_from_slice(&entry);
        offset += entry.len();
    }
    bytes
}

#[test]
fn file_reads_are_bounded_and_preserve_position() {
    use flintusk_image::{read_iso_file, read_iso_root};
    let mut source = file(&content_fixture());
    let entries = read_iso_root(&mut source).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();
    for (index, offset, capacity, expected) in [
        (1, 0, 5, b"hello".as_slice()),
        (1, 5, 16, b", world!"),
        (1, 12, 16, b"!"),
        (1, 13, 16, b""),
        (1, u64::MAX, 16, b""),
        (1, 0, 0, b""),
        (2, 2047, 3, &[0xff; 3]),
        (2, 4095, 16, &[0xff]),
        (3, 0, 16, &[0xaa; 16]),
        (4, 0, 16, b""),
    ] {
        let mut buffer = [0x55; 16];
        let count = read_iso_file(
            &mut source,
            &entries[index],
            offset,
            &mut buffer[..capacity],
        )
        .unwrap();
        assert_eq!(count, expected.len());
        assert_eq!(&buffer[..count], expected);
        assert_eq!(&buffer[count..], vec![0x55; 16 - count]);
        assert_eq!(source.stream_position().unwrap(), 123);
    }
}

#[test]
fn file_reads_reject_invalid_extents_and_truncation() {
    use flintusk_image::{read_iso_file, read_iso_root};
    use std::io::ErrorKind::InvalidData;
    let bytes = content_fixture();
    let mut source = file(&bytes);
    let entries = read_iso_root(&mut source).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();
    let mut buffer = [0x55; 16];
    assert_eq!(
        read_iso_file(&mut source, &entries[0], 0, &mut buffer)
            .unwrap_err()
            .kind(),
        InvalidData
    );
    assert_eq!(source.stream_position().unwrap(), 123);
    for (offset, size) in [
        (21 * 2048 + 1, 13),
        (25 * 2048, 1),
        (26 * 2048, 0),
        (u64::MAX - 2047, 2048),
        (21 * 2048, u64::MAX),
    ] {
        let mut entry = entries[1].clone();
        entry.offset_bytes = offset;
        entry.size_bytes = size;
        assert_eq!(
            read_iso_file(&mut source, &entry, u64::MAX, &mut [])
                .unwrap_err()
                .kind(),
            InvalidData
        );
        assert_eq!(source.stream_position().unwrap(), 123);
    }
    // Trailing bytes outside the declared volume cannot satisfy an extent.
    let mut trailing = bytes.clone();
    trailing.resize(26 * SECTOR, 0);
    let mut source = file(&trailing);
    let mut entry = entries[3].clone();
    entry.size_bytes = SECTOR as u64 + 1;
    source.seek(SeekFrom::Start(123)).unwrap();
    assert!(read_iso_file(&mut source, &entry, 0, &mut buffer).is_err());
    assert_eq!(source.stream_position().unwrap(), 123);
    let mut source = file(&bytes[..21 * SECTOR + 12]);
    source.seek(SeekFrom::Start(123)).unwrap();
    assert!(read_iso_file(&mut source, &entries[1], 0, &mut buffer).is_err());
    assert_eq!(source.stream_position().unwrap(), 123);
}

fn uefi_result(bytes: &[u8]) -> std::io::Result<Option<flintusk_image::IsoEntry>> {
    let mut source = file(bytes);
    let position = bytes.len() as u64 + 123;
    source.seek(SeekFrom::Start(position)).unwrap();
    let result = flintusk_image::find_uefi_x64(&mut source);
    assert_eq!(source.stream_position().unwrap(), position);
    result
}

#[test]
fn finds_uefi_x64_with_or_without_version() {
    for name in [b"BOOTX64.EFI".as_slice(), b"BOOTX64.EFI;1"] {
        let mut bytes = nested_fixture();
        let offset = 21 * SECTOR + 68;
        bytes[offset..22 * SECTOR].fill(0);
        let entry = record(name, 23, 12, 0);
        bytes[offset..offset + entry.len()].copy_from_slice(&entry);
        assert_eq!(
            uefi_result(&bytes).unwrap(),
            Some(flintusk_image::IsoEntry {
                name: String::from_utf8(name.to_vec()).unwrap(),
                offset_bytes: 23 * 2048,
                size_bytes: 12,
                is_dir: false,
            })
        );
    }
}

#[test]
fn missing_uefi_path_components() {
    for block in [18, 20, 21] {
        let mut bytes = nested_fixture();
        bytes[block * SECTOR + 68 + 33] = b'X';
        assert_eq!(uefi_result(&bytes).unwrap(), None);
    }
    let mut bytes = nested_fixture();
    bytes[21 * SECTOR + 68 + 33 + 12] = b'2';
    assert_eq!(uefi_result(&bytes).unwrap(), None);
}

#[test]
fn rejects_ambiguous_uefi_paths() {
    for (block, entry) in [
        (18, record(b"EFI", 22, 2048, 2)),
        (20, record(b"BOOT", 22, 2048, 2)),
        (21, record(b"BOOTX64.EFI", 22, 12, 0)),
        (21, record(b"BOOTX64.EFI;1", 22, 12, 0)),
    ] {
        let mut bytes = nested_fixture();
        let mut offset = block * SECTOR;
        while bytes[offset] != 0 {
            offset += usize::from(bytes[offset]);
        }
        bytes[offset..offset + entry.len()].copy_from_slice(&entry);
        assert_eq!(
            uefi_result(&bytes).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData,
            "ambiguous path at block {block}"
        );
    }
}

#[test]
fn invalid_uefi_path_entry_types() {
    for (block, flags) in [(18, 0), (20, 0), (21, 2)] {
        let mut bytes = nested_fixture();
        bytes[block * SECTOR + 68 + 25] = flags;
        assert_eq!(
            uefi_result(&bytes).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}

#[test]
fn invalid_uefi_path_extents() {
    for block in [18, 20, 21] {
        let mut bytes = nested_fixture();
        let offset = block * SECTOR + 68;
        both32(&mut bytes[offset + 2..offset + 10], 24);
        assert_eq!(
            uefi_result(&bytes).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
    for block in [18, 20] {
        let mut bytes = nested_fixture();
        let offset = block * SECTOR + 68;
        both32(&mut bytes[offset + 10..offset + 18], 0);
        assert_eq!(
            uefi_result(&bytes).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}

#[test]
fn copies_large_iso_file_exactly() {
    use flintusk_image::{copy_iso_file, read_iso_root};
    use std::io::Read;
    let mut bytes = root_fixture();
    let start = 22 * SECTOR;
    let len: usize = 1024 * 1024 + 17;
    let next = start + len.div_ceil(SECTOR) * SECTOR;
    bytes.resize(next + SECTOR, 0xee);
    let sectors = bytes.len() / SECTOR;
    both32(
        &mut bytes[16 * SECTOR + 80..16 * SECTOR + 88],
        sectors as u32,
    );
    both32(&mut bytes[19 * SECTOR + 10..19 * SECTOR + 18], len as u32);
    for (index, byte) in bytes[start..start + len].iter_mut().enumerate() {
        *byte = (index % 251) as u8;
    }
    let mut source = file(&bytes);
    let entry = &read_iso_root(&mut source).unwrap()[2];
    let position = bytes.len() as u64 + 123;
    source.seek(SeekFrom::Start(position)).unwrap();
    let mut destination = file(b"");
    assert_eq!(
        copy_iso_file(&mut source, entry, &mut destination).unwrap(),
        len as u64
    );
    assert_eq!(source.stream_position().unwrap(), position);
    destination.rewind().unwrap();
    let mut copied = Vec::new();
    destination.read_to_end(&mut copied).unwrap();
    assert_eq!(copied, bytes[start..start + len]);
}

#[test]
fn copies_empty_and_adjacent_iso_files() {
    use flintusk_image::{copy_iso_file, read_iso_root};
    let mut source = file(&content_fixture());
    let entries = read_iso_root(&mut source).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();
    for (index, expected) in [
        (1, b"hello, world!".as_slice()),
        (2, &[0xff; 4096]),
        (3, &[0xaa; 16]),
        (4, b""),
    ] {
        let mut destination = vec![0x55];
        assert_eq!(
            copy_iso_file(&mut source, &entries[index], &mut destination).unwrap(),
            expected.len() as u64
        );
        assert_eq!(destination[0], 0x55);
        assert_eq!(&destination[1..], expected);
        assert_eq!(source.stream_position().unwrap(), 123);
    }
}

#[test]
fn copy_rejects_invalid_iso_extents_before_writing() {
    use flintusk_image::{copy_iso_file, read_iso_root};
    use std::io::ErrorKind::InvalidData;
    let mut bytes = content_fixture();
    let mut source = file(&bytes);
    let entries = read_iso_root(&mut source).unwrap();
    bytes.resize(26 * SECTOR, 0);
    let mut source = file(&bytes);
    let mut invalid_entries = vec![entries[0].clone()];
    for (offset, size) in [
        (21 * 2048 + 1, 13),
        (25 * 2048, 1),
        (26 * 2048, 0),
        (u64::MAX - 2047, 2048),
        (21 * 2048, u64::MAX),
    ] {
        let mut entry = entries[1].clone();
        entry.offset_bytes = offset;
        entry.size_bytes = size;
        invalid_entries.push(entry);
    }
    source.seek(SeekFrom::Start(123)).unwrap();
    for entry in invalid_entries {
        let mut destination = Vec::new();
        assert_eq!(
            copy_iso_file(&mut source, &entry, &mut destination)
                .unwrap_err()
                .kind(),
            InvalidData
        );
        assert!(destination.is_empty());
        assert_eq!(source.stream_position().unwrap(), 123);
    }
}

#[test]
fn copy_rejects_truncated_iso() {
    use flintusk_image::{copy_iso_file, read_iso_root};
    let bytes = content_fixture();
    let entries = read_iso_root(&mut file(&bytes)).unwrap();
    let mut source = file(&bytes[..21 * SECTOR + 12]);
    source.seek(SeekFrom::Start(123)).unwrap();
    let mut destination = Vec::new();
    assert!(copy_iso_file(&mut source, &entries[1], &mut destination).is_err());
    assert!(destination.is_empty());
    assert_eq!(source.stream_position().unwrap(), 123);
}

#[test]
fn copy_propagates_destination_errors_and_restores_position() {
    use flintusk_image::{copy_iso_file, read_iso_root};
    use std::io::{self, ErrorKind};
    struct FailingWriter(usize);
    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.0 == 0 {
                return Err(io::Error::new(ErrorKind::BrokenPipe, "destination failed"));
            }
            let count = self.0.min(bytes.len());
            self.0 -= count;
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut source = file(&content_fixture());
    let entries = read_iso_root(&mut source).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();
    for limit in [0, 5] {
        let mut destination = FailingWriter(limit);
        assert_eq!(
            copy_iso_file(&mut source, &entries[1], &mut destination)
                .unwrap_err()
                .kind(),
            ErrorKind::BrokenPipe
        );
        assert_eq!(destination.0, 0);
        assert_eq!(source.stream_position().unwrap(), 123);
    }
}

fn windows_fixture(sources: &[Vec<u8>], files: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = root_fixture();
    bytes[18 * SECTOR + 68..].fill(0);
    let mut offset = 18 * SECTOR + 68;
    for entry in sources {
        bytes[offset..offset + entry.len()].copy_from_slice(entry);
        offset += entry.len();
    }
    let mut offset = 20 * SECTOR;
    for entry in [record(&[0], 20, 2048, 2), record(&[1], 18, 4096, 2)]
        .iter()
        .chain(files)
    {
        bytes[offset..offset + entry.len()].copy_from_slice(entry);
        offset += entry.len();
    }
    bytes
}

fn windows_result(bytes: &[u8]) -> Result<Option<flintusk_image::IsoEntry>, std::io::ErrorKind> {
    let mut source = file(bytes);
    let position = bytes.len() as u64 + 123;
    source.seek(SeekFrom::Start(position)).unwrap();
    let result = flintusk_image::find_windows_boot_wim(&mut source);
    assert_eq!(source.stream_position().unwrap(), position);
    result.map_err(|err| err.kind())
}

#[test]
fn windows_boot_wim_exact_extent() {
    use flintusk_image::IsoEntry;
    let sources = record(b"SOURCES", 20, 2048, 2);
    for name in ["BOOT.WIM", "BOOT.WIM;1"] {
        let bytes = windows_fixture(
            std::slice::from_ref(&sources),
            &[record(name.as_bytes(), 22, 4095, 0)],
        );
        assert_eq!(
            windows_result(&bytes),
            Ok(Some(IsoEntry {
                name: name.into(),
                offset_bytes: 22 * 2048,
                size_bytes: 4095,
                is_dir: false,
            }))
        );
    }
}

#[test]
fn windows_boot_wim_missing_path() {
    let sources = record(b"SOURCES", 20, 2048, 2);
    let boot = record(b"BOOT.WIM;1", 22, 4095, 0);
    assert_eq!(windows_result(&windows_fixture(&[], &[boot])), Ok(None));
    for name in [b"INSTALL.WIM;1".as_slice(), b"BOOT.WIM;2", b"BOOT.WIM.BAK"] {
        let bytes = windows_fixture(std::slice::from_ref(&sources), &[record(name, 22, 4095, 0)]);
        assert_eq!(windows_result(&bytes), Ok(None));
    }
    assert_eq!(windows_result(&windows_fixture(&[sources], &[])), Ok(None));
}

#[test]
fn windows_boot_wim_rejects_malformed_extents_and_types() {
    use std::io::ErrorKind::InvalidData;
    let sources = record(b"SOURCES", 20, 2048, 2);
    let boot = record(b"BOOT.WIM;1", 22, 4095, 0);
    for entry in [
        record(b"SOURCES", 24, 2048, 2),
        record(b"SOURCES", 20, 0, 2),
        record(b"SOURCES", 20, 2048, 0),
    ] {
        assert_eq!(
            windows_result(&windows_fixture(&[entry], std::slice::from_ref(&boot))),
            Err(InvalidData)
        );
    }
    for entry in [
        record(b"BOOT.WIM;1", 24, 1, 0),
        record(b"BOOT.WIM;1", 22, 4097, 0),
        record(b"BOOT.WIM;1", 22, 2048, 2),
        record(b"BOOT.WIM;1", 22, 4095, 128),
    ] {
        assert_eq!(
            windows_result(&windows_fixture(std::slice::from_ref(&sources), &[entry])),
            Err(InvalidData)
        );
    }
    let bytes = windows_fixture(&[sources], &[boot]);
    assert_eq!(windows_result(&bytes[..bytes.len() - 1]), Err(InvalidData));
}

#[test]
fn windows_boot_wim_rejects_ambiguous_paths() {
    use std::io::ErrorKind::InvalidData;
    let sources = record(b"SOURCES", 20, 2048, 2);
    let boot = record(b"BOOT.WIM;1", 22, 4095, 0);
    assert_eq!(
        windows_result(&windows_fixture(
            &[sources.clone(), sources.clone()],
            std::slice::from_ref(&boot),
        )),
        Err(InvalidData)
    );
    for name in [b"BOOT.WIM;1".as_slice(), b"BOOT.WIM"] {
        assert_eq!(
            windows_result(&windows_fixture(
                std::slice::from_ref(&sources),
                &[boot.clone(), record(name, 22, 4095, 0)],
            )),
            Err(InvalidData)
        );
    }
}

fn install_result(bytes: &[u8]) -> Result<Option<flintusk_image::IsoEntry>, std::io::ErrorKind> {
    let mut source = file(bytes);
    let position = bytes.len() as u64 + 123;
    source.seek(SeekFrom::Start(position)).unwrap();
    let result = flintusk_image::find_windows_install_wim(&mut source);
    assert_eq!(source.stream_position().unwrap(), position);
    result.map_err(|err| err.kind())
}

#[test]
fn windows_install_wim_exact_extent() {
    use flintusk_image::IsoEntry;
    let sources = record(b"SOURCES", 20, 2048, 2);
    for (name, size) in [
        ("INSTALL.WIM;1", 4095),
        ("INSTALL.WIM", 4096),
        ("INSTALL.WIM;1", 0),
    ] {
        let bytes = windows_fixture(
            std::slice::from_ref(&sources),
            &[
                record(b"BOOT.WIM;1", 21, 2048, 0),
                record(name.as_bytes(), 22, size, 0),
            ],
        );
        assert_eq!(
            install_result(&bytes),
            Ok(Some(IsoEntry {
                name: name.into(),
                offset_bytes: 22 * 2048,
                size_bytes: u64::from(size),
                is_dir: false,
            }))
        );
    }
}

#[test]
fn windows_install_wim_missing_path() {
    let sources = record(b"SOURCES", 20, 2048, 2);
    let install = record(b"INSTALL.WIM;1", 22, 4095, 0);
    assert_eq!(install_result(&root_fixture()), Ok(None));
    assert_eq!(
        install_result(&windows_fixture(&[], std::slice::from_ref(&install))),
        Ok(None)
    );
    for name in [b"sources".as_slice(), b"Sources"] {
        let bytes = windows_fixture(&[record(name, 20, 2048, 2)], std::slice::from_ref(&install));
        assert_eq!(install_result(&bytes), Ok(None));
    }
    for name in [
        b"BOOT.WIM;1".as_slice(),
        b"INSTALL.WIM;2",
        b"INSTALL.WIM.BAK",
        b"install.wim;1",
        b"Install.WIM;1",
    ] {
        let bytes = windows_fixture(std::slice::from_ref(&sources), &[record(name, 22, 4095, 0)]);
        assert_eq!(install_result(&bytes), Ok(None));
    }
    assert_eq!(install_result(&windows_fixture(&[sources], &[])), Ok(None));
}

#[test]
fn windows_install_wim_rejects_malformed_extents_and_types() {
    use std::io::ErrorKind::InvalidData;
    let sources = record(b"SOURCES", 20, 2048, 2);
    let install = record(b"INSTALL.WIM;1", 22, 4095, 0);
    for entry in [
        record(b"SOURCES", 24, 2048, 2),
        record(b"SOURCES", 20, 0, 2),
        record(b"SOURCES", 20, 2048, 0),
    ] {
        assert_eq!(
            install_result(&windows_fixture(&[entry], std::slice::from_ref(&install))),
            Err(InvalidData)
        );
    }
    for entry in [
        record(b"INSTALL.WIM;1", 24, 1, 0),
        record(b"INSTALL.WIM;1", 22, 4097, 0),
        record(b"INSTALL.WIM;1", 22, 2048, 2),
        record(b"INSTALL.WIM;1", 22, 4095, 128),
    ] {
        assert_eq!(
            install_result(&windows_fixture(std::slice::from_ref(&sources), &[entry])),
            Err(InvalidData)
        );
    }
    let bytes = windows_fixture(&[sources], &[install]);
    assert_eq!(install_result(&bytes[..bytes.len() - 1]), Err(InvalidData));
    assert_eq!(install_result(&[]), Err(InvalidData));
}

#[test]
fn windows_install_wim_rejects_ambiguous_paths() {
    use std::io::ErrorKind::InvalidData;
    let sources = record(b"SOURCES", 20, 2048, 2);
    let install = record(b"INSTALL.WIM;1", 22, 4095, 0);
    assert_eq!(
        install_result(&windows_fixture(
            &[sources.clone(), sources.clone()],
            std::slice::from_ref(&install)
        )),
        Err(InvalidData)
    );
    for name in [b"INSTALL.WIM;1".as_slice(), b"INSTALL.WIM"] {
        assert_eq!(
            install_result(&windows_fixture(
                std::slice::from_ref(&sources),
                &[install.clone(), record(name, 22, 4095, 0)]
            )),
            Err(InvalidData)
        );
    }
}

fn install_prefix(files: &[Vec<u8>], blocks: u32) -> Vec<u8> {
    let mut bytes = windows_fixture(&[record(b"SOURCES", 20, 2048, 2)], files);
    both32(&mut bytes[16 * SECTOR + 80..16 * SECTOR + 88], blocks);
    bytes
}

fn sparse_install_fixture(files: &[Vec<u8>], blocks: u32) -> File {
    let source = file(&install_prefix(files, blocks));
    source.set_len(u64::from(blocks) * SECTOR as u64).unwrap();
    source
}

fn large_install_fixture(files: &[Vec<u8>], blocks: u32) -> VirtualFile {
    VirtualFile::new(
        install_prefix(files, blocks),
        u64::from(blocks) * SECTOR as u64,
    )
}

#[test]
fn virtual_file_reads_across_holes_and_preserves_position_on_invalid_seek() {
    use std::io::{ErrorKind, Read};

    let mut source = VirtualFile::new(vec![1, 2], 6).with_segment(4, vec![3, 4]);
    source.seek(SeekFrom::End(-5)).unwrap();
    let mut buf = [9; 6];
    assert_eq!(source.read(&mut buf).unwrap(), 5);
    assert_eq!(buf, [2, 0, 0, 3, 4, 9]);
    assert_eq!(source.read(&mut buf).unwrap(), 0);
    assert_eq!(
        source.seek(SeekFrom::Current(-7)).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(source.stream_position().unwrap(), 6);
}

fn install_extents(
    source: &mut (impl std::io::Read + Seek),
) -> std::io::Result<Option<flintusk_image::IsoFileExtents>> {
    source.seek(SeekFrom::Start(123)).unwrap();
    let result = flintusk_image::find_windows_install_wim_extents(source);
    assert_eq!(source.stream_position().unwrap(), 123);
    result
}

#[test]
fn windows_install_wim_multi_extent_order_and_length() {
    let name = b"INSTALL.WIM;1";
    let first_size = u32::MAX - 2047;
    let first_block = 100;
    let last_size = 4097;
    let mut source = large_install_fixture(
        &[
            record(name, first_block, first_size, 128),
            record(name, 24, last_size, 0),
        ],
        first_block + first_size / 2048,
    );
    let found = install_extents(&mut source).unwrap().unwrap();
    assert_eq!(found.size_bytes, (1u64 << 32) + 2049);
    assert_eq!(found.extents.len(), 2);
    for (entry, (block, size)) in found
        .extents
        .iter()
        .zip([(first_block, first_size), (24, last_size)])
    {
        assert_eq!(entry.name, "INSTALL.WIM;1");
        assert_eq!(entry.offset_bytes, u64::from(block) * 2048);
        assert_eq!(entry.size_bytes, u64::from(size));
        assert!(!entry.is_dir);
    }
    assert_eq!(
        flintusk_image::find_windows_install_wim(&mut source)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(source.stream_position().unwrap(), 123);
}

#[test]
fn windows_install_wim_multi_extent_rejects_invalid_chains() {
    let name = b"INSTALL.WIM;1";
    let first = record(name, 24, 2048, 128);
    let last = record(name, 25, 17, 0);
    let mut wrapped_block = record(name, u32::MAX, 17, 0);
    wrapped_block[1] = 1;
    let mut inconsistent_size = last.clone();
    inconsistent_size[17] ^= 1;
    let mut overlong_chain = vec![record(name, 24, 16384, 128); 4];
    overlong_chain.push(last.clone());
    for files in [
        vec![first.clone()],
        vec![first.clone(), record(&[0], 20, 2048, 2), last.clone()],
        vec![first.clone(), record(b"INSTALL.WIM", 25, 17, 0)],
        vec![
            first.clone(),
            record(b"OTHER.WIM;1", 25, 17, 0),
            last.clone(),
        ],
        vec![first.clone(), record(name, 25, 17, 2)],
        vec![first.clone(), record(name, 25, 17, 1)],
        vec![record(name, 24, 2047, 128), last.clone()],
        vec![record(name, 24, 0, 128), last.clone()],
        vec![first.clone(), record(name, 25, 0, 0)],
        vec![first.clone(), record(name, 32, 1, 0)],
        vec![first.clone(), record(name, u32::MAX, u32::MAX, 0)],
        vec![first.clone(), wrapped_block],
        vec![first.clone(), inconsistent_size],
        overlong_chain,
        vec![first.clone(), record(name, 24, 17, 0)],
        vec![first.clone(), last.clone(), last.clone()],
        vec![record(b"OTHER.WIM;1", 24, 2048, 128), last.clone()],
    ] {
        let mut source = sparse_install_fixture(&files, 32);
        source.set_len(33 * SECTOR as u64).unwrap();
        assert_eq!(
            install_extents(&mut source).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData,
            "{files:?}"
        );
    }
}

#[test]
fn windows_install_wim_extents_single_and_missing() {
    for size in [0, 17] {
        let mut source = sparse_install_fixture(&[record(b"INSTALL.WIM", 24, size, 0)], 32);
        let found = install_extents(&mut source).unwrap().unwrap();
        assert_eq!(found.size_bytes, u64::from(size));
        assert_eq!(
            found.extents,
            [flintusk_image::find_windows_install_wim(&mut source)
                .unwrap()
                .unwrap()]
        );
    }
    let mut source = sparse_install_fixture(&[record(b"INSTALL.WIM;2", 24, 17, 0)], 32);
    assert_eq!(install_extents(&mut source).unwrap(), None);
}

#[test]
fn windows_install_wim_multi_extent_across_directory_blocks() {
    let name = b"INSTALL.WIM;1";
    let mut bytes = windows_fixture(
        &[record(b"SOURCES", 20, 4096, 2)],
        &[record(name, 24, 2048, 128)],
    );
    both32(&mut bytes[16 * SECTOR + 80..16 * SECTOR + 88], 32);
    let middle = record(name, 28, 2048, 128);
    let last = record(name, 26, 19, 0);
    bytes[21 * SECTOR..21 * SECTOR + middle.len()].copy_from_slice(&middle);
    let offset = 21 * SECTOR + middle.len();
    bytes[offset..offset + last.len()].copy_from_slice(&last);
    let mut source = file(&bytes);
    source.set_len(32 * SECTOR as u64).unwrap();
    let found = install_extents(&mut source).unwrap().unwrap();
    assert_eq!(found.size_bytes, 4096 + 19);
    assert_eq!(
        found
            .extents
            .iter()
            .map(|entry| entry.offset_bytes / SECTOR as u64)
            .collect::<Vec<_>>(),
        [24, 28, 26]
    );
    source.set_len(31 * SECTOR as u64).unwrap();
    assert_eq!(
        install_extents(&mut source).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
}

#[test]
fn install_wim_stream_reads_and_seeks_across_extents() {
    use std::io::{ErrorKind, Read};

    let name = b"INSTALL.WIM;1";
    let mut source =
        sparse_install_fixture(&[record(name, 28, 2048, 128), record(name, 24, 3, 0)], 32);
    source.seek(SeekFrom::Start(28 * SECTOR as u64)).unwrap();
    source.write_all(&[b'a'; SECTOR]).unwrap();
    source.write_all(b"wrong").unwrap();
    source.seek(SeekFrom::Start(24 * SECTOR as u64)).unwrap();
    source.write_all(b"bcdef").unwrap();
    let extents = install_extents(&mut source).unwrap().unwrap();
    let mut stream = extents.reader(&mut source).unwrap();
    assert_eq!(stream.stream_position().unwrap(), 0);
    assert_eq!(stream.seek(SeekFrom::Start(2047)).unwrap(), 2047);
    let mut bytes = [0; 4];
    stream.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"abcd");
    assert_eq!(stream.read(&mut bytes).unwrap(), 0);
    assert_eq!(stream.seek(SeekFrom::End(-3)).unwrap(), 2048);
    stream.read_exact(&mut bytes[..3]).unwrap();
    assert_eq!(&bytes[..3], b"bcd");
    assert_eq!(stream.seek(SeekFrom::Current(-4)).unwrap(), 2047);
    for invalid in [
        SeekFrom::Start(2052),
        SeekFrom::Start(u64::MAX),
        SeekFrom::Current(i64::MIN),
        SeekFrom::Current(i64::MAX),
        SeekFrom::End(1),
        SeekFrom::End(-2052),
    ] {
        assert_eq!(
            stream.seek(invalid).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(stream.stream_position().unwrap(), 2047);
    }
    assert_eq!(stream.read(&mut []).unwrap(), 0);
    assert_eq!(stream.stream_position().unwrap(), 2047);
}

#[test]
fn install_wim_stream_rejects_invalid_ranges_and_truncation() {
    use std::io::{ErrorKind, Read};

    let mut source = sparse_install_fixture(&[record(b"INSTALL.WIM", 24, 17, 0)], 32);
    let extents = install_extents(&mut source).unwrap().unwrap();
    for (offset, size, total, is_dir) in [
        (u64::MAX, 17, 17, false),
        (32 * 2048, 17, 17, false),
        (24 * 2048, 17, 18, false),
        (24 * 2048, 17, 17, true),
    ] {
        let mut invalid = extents.clone();
        invalid.extents[0].offset_bytes = offset;
        invalid.extents[0].size_bytes = size;
        invalid.extents[0].is_dir = is_dir;
        invalid.size_bytes = total;
        assert_eq!(
            invalid.reader(&mut source).err().unwrap().kind(),
            ErrorKind::InvalidData
        );
    }
    let clone = source.try_clone().unwrap();
    let mut stream = extents.reader(&mut source).unwrap();
    clone.set_len(24 * 2048 + 2).unwrap();
    let mut bytes = [0; 17];
    assert_eq!(
        stream.read_exact(&mut bytes).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    drop(stream);
    assert_eq!(
        extents.reader(&mut source).err().unwrap().kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn install_wim_stream_seeks_beyond_four_gib() {
    use std::io::Read;

    let first_size = u32::MAX - 2047;
    let mut source = large_install_fixture(
        &[
            record(b"INSTALL.WIM", 100, first_size, 128),
            record(b"INSTALL.WIM", 24, 4097, 0),
        ],
        100 + first_size / 2048,
    )
    .with_segment(100 * 2048 + u64::from(first_size) - 1, vec![b'a'])
    .with_segment(24 * 2048, vec![b'b'])
    .with_segment(25 * 2048, vec![b'c']);
    let extents = install_extents(&mut source).unwrap().unwrap();
    let mut stream = extents.reader(&mut source).unwrap();
    assert_eq!(stream.seek(SeekFrom::End(0)).unwrap(), (1u64 << 32) + 2049);
    stream
        .seek(SeekFrom::Start(u64::from(first_size) - 1))
        .unwrap();
    let mut bytes = [0; 2];
    stream.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"ab");
    stream.seek(SeekFrom::Start(1u64 << 32)).unwrap();
    stream.read_exact(&mut bytes[..1]).unwrap();
    assert_eq!(bytes[0], b'c');
}

#[test]
fn wim_header_spans_extent_stream_and_restores_cursor() {
    use flintusk_image::{IsoEntry, IsoFileExtents, read_wim_header};

    let mut header = [0; 208];
    header[..8].copy_from_slice(b"MSWIM\0\0\0");
    header[8..12].copy_from_slice(&208u32.to_le_bytes());
    header[40..42].copy_from_slice(&1u16.to_le_bytes());
    header[42..44].copy_from_slice(&1u16.to_le_bytes());
    let mut source = file(&[0; 512]);
    source.seek(SeekFrom::Start(300)).unwrap();
    source.write_all(&header[..60]).unwrap();
    source.seek(SeekFrom::Start(100)).unwrap();
    source.write_all(&header[60..]).unwrap();
    let extents = IsoFileExtents {
        extents: [(300, 60), (100, 148)]
            .into_iter()
            .map(|(offset_bytes, size_bytes)| IsoEntry {
                name: "INSTALL.WIM".into(),
                offset_bytes,
                size_bytes,
                is_dir: false,
            })
            .collect(),
        size_bytes: 208,
    };
    let mut stream = extents.reader(&mut source).unwrap();
    stream.seek(SeekFrom::Start(67)).unwrap();
    assert_eq!(read_wim_header(&mut stream).unwrap().part_number, 1);
    assert_eq!(stream.stream_position().unwrap(), 67);
    drop(stream);
    source.seek(SeekFrom::Start(300)).unwrap();
    source.write_all(b"X").unwrap();
    let mut stream = extents.reader(&mut source).unwrap();
    stream.seek(SeekFrom::Start(67)).unwrap();
    assert_eq!(
        read_wim_header(&mut stream).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(stream.stream_position().unwrap(), 67);
}

fn split_wim_fixture() -> Vec<u8> {
    fn resource(bytes: &mut [u8], at: usize, flags: u8, size: u64, offset: u64) {
        bytes[at..at + 8].copy_from_slice(&(size | (u64::from(flags) << 56)).to_le_bytes());
        bytes[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
        bytes[at + 16..at + 24].copy_from_slice(&size.to_le_bytes());
    }

    let mut bytes = vec![0; 2128];
    bytes[..8].copy_from_slice(b"MSWIM\0\0\0");
    bytes[8..12].copy_from_slice(&208u32.to_le_bytes());
    bytes[12..16].copy_from_slice(&0x10d00u32.to_le_bytes());
    bytes[40..42].copy_from_slice(&1u16.to_le_bytes());
    bytes[42..44].copy_from_slice(&1u16.to_le_bytes());
    bytes[44..48].copy_from_slice(&1u32.to_le_bytes());
    resource(&mut bytes, 48, 2, 100, 2028);
    resource(&mut bytes, 72, 0, 8, 238);
    // The first lookup record straddles the logical sector boundary at 2048.
    resource(&mut bytes, 2028, 0, 20, 208);
    resource(&mut bytes, 2078, 2, 10, 228);
    bytes[2052..2054].copy_from_slice(&1u16.to_le_bytes());
    bytes[2102..2104].copy_from_slice(&1u16.to_le_bytes());
    bytes
}

fn split_iso_fixture(wim: &[u8], fragmented: bool) -> Vec<u8> {
    let name = b"INSTALL.WIM;1";
    let entries = if fragmented {
        vec![
            record(name, 26, SECTOR as u32, 128),
            record(name, 22, (wim.len() - SECTOR) as u32, 0),
        ]
    } else {
        vec![record(name, 22, wim.len() as u32, 0)]
    };
    let mut bytes = windows_fixture(&[record(b"SOURCES", 20, 2048, 2)], &entries);
    bytes.resize(28 * SECTOR, 0xee);
    both32(&mut bytes[16 * SECTOR + 80..16 * SECTOR + 88], 28);
    if fragmented {
        bytes[26 * SECTOR..27 * SECTOR].copy_from_slice(&wim[..SECTOR]);
        bytes[22 * SECTOR..22 * SECTOR + wim.len() - SECTOR].copy_from_slice(&wim[SECTOR..]);
    } else {
        bytes[22 * SECTOR..22 * SECTOR + wim.len()].copy_from_slice(wim);
    }
    bytes
}

fn install_split_result(
    bytes: &[u8],
    limit: u64,
) -> std::io::Result<Option<Vec<flintusk_image::WimSplitPart>>> {
    let mut fixture = tempfile::NamedTempFile::new().unwrap();
    fixture.write_all(bytes).unwrap();
    let mut source = File::open(fixture.path()).unwrap();
    let position = bytes.len() as u64 + 123;
    source.seek(SeekFrom::Start(position)).unwrap();
    let result = flintusk_image::plan_windows_install_wim_split(&mut source, limit);
    assert_eq!(source.stream_position().unwrap(), position);
    result
}

#[test]
fn install_wim_split_layout_matches_across_extent_boundaries() {
    let wim = split_wim_fixture();
    let contiguous = split_iso_fixture(&wim, false);
    let fragmented = split_iso_fixture(&wim, true);
    for (limit, sizes) in [
        (346, &[346][..]),
        (345, &[276, 286][..]),
        (286, &[276, 286][..]),
    ] {
        let expected = flintusk_image::plan_wim_split(&mut file(&wim), limit).unwrap();
        assert_eq!(
            expected
                .iter()
                .map(|part| part.size_bytes)
                .collect::<Vec<_>>(),
            sizes
        );
        assert_eq!(expected[0].resources[0].lookup_index, 1);
        assert_eq!(expected[0].resources[0].resource.offset, 228);
        for bytes in [&contiguous, &fragmented] {
            assert_eq!(
                install_split_result(bytes, limit).unwrap(),
                Some(expected.clone())
            );
        }
    }
    for bytes in [&contiguous, &fragmented] {
        assert_eq!(
            install_split_result(bytes, 285).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}

// Physical resource sizes and offsets from the uncompressed wimlib split fixture.
fn ordered_wim_fixture(order: &[usize]) -> Vec<u8> {
    let sizes = [620_000u64, 410_000, 380_000, 270_000, 190_000, 768, 32];
    let offsets = [
        208u64, 620_208, 1_030_208, 1_410_208, 1_680_208, 1_870_208, 1_870_976,
    ];
    let table = 1_871_008;
    let table_size = order.len() * 50;
    let mut bytes = split_wim_fixture();
    bytes.resize(table + table_size + 798, 0);
    bytes[48..148].fill(0);
    bytes[44..48]
        .copy_from_slice(&(order.iter().filter(|&&i| i >= 5).count() as u32).to_le_bytes());
    let mut resource = |at: usize, flags: u8, size: u64, offset: u64| {
        bytes[at..at + 8].copy_from_slice(&(size | (u64::from(flags) << 56)).to_le_bytes());
        bytes[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
        bytes[at + 16..at + 24].copy_from_slice(&size.to_le_bytes());
    };
    resource(48, 2, table_size as u64, table as u64);
    resource(72, 2, 798, (table + table_size) as u64);
    for (index, &id) in order.iter().enumerate() {
        resource(
            table + index * 50,
            if id >= 5 { 2 } else { 0 },
            sizes[id],
            offsets[id],
        );
    }
    for index in 0..order.len() {
        let at = table + index * 50 + 24;
        bytes[at..at + 2].copy_from_slice(&1u16.to_le_bytes());
    }
    bytes
}

#[test]
fn wim_split_matches_reference_physical_order() {
    use std::io::Read;

    for order in [[5, 4, 3, 2, 1, 0], [2, 4, 5, 0, 3, 1]] {
        let bytes = ordered_wim_fixture(&order);
        let mut source = file(&bytes);
        for (limit, expected) in [
            (
                10 << 20,
                vec![vec![
                    (5, 1_870_208),
                    (0, 208),
                    (1, 620_208),
                    (2, 1_030_208),
                    (3, 1_410_208),
                    (4, 1_680_208),
                ]],
            ),
            (
                1 << 20,
                vec![
                    vec![(5, 1_030_208), (0, 208), (1, 620_208)],
                    vec![(2, 208), (3, 380_208), (4, 650_208)],
                ],
            ),
        ] {
            source.seek(SeekFrom::Start(123)).unwrap();
            let parts = flintusk_image::plan_wim_split(&mut source, limit).unwrap();
            assert_eq!(source.stream_position().unwrap(), 123);
            assert_eq!(parts.len(), expected.len());
            for (part, expected) in parts.iter().zip(expected) {
                let actual: Vec<_> = part
                    .resources
                    .iter()
                    .map(|r| (r.lookup_index, r.destination_offset))
                    .collect();
                let expected: Vec<_> = expected
                    .into_iter()
                    .map(|(id, offset)| {
                        (order.iter().position(|&i| i == id).unwrap() as u64, offset)
                    })
                    .collect();
                assert_eq!(actual, expected);
            }
            source.rewind().unwrap();
            let mut actual_bytes = Vec::new();
            source.read_to_end(&mut actual_bytes).unwrap();
            assert_eq!(actual_bytes, bytes);
        }
    }
}

#[test]
fn wim_split_matches_reference_mixed_compression_order() {
    use std::io::Read;

    // Source descriptors measured from a mixed LZX wimlib 1.14.4 capture.
    let descriptors = [
        (208u64, 620_974u64, 930_000u64, 4u8),
        (621_182, 410_000, 410_000, 0),
        (1_031_182, 380_670, 570_000, 4),
        (1_411_852, 270_526, 405_000, 4),
        (1_682_378, 190_374, 285_000, 4),
        (1_872_752, 306, 768, 6),
    ];
    for order in [[5, 4, 3, 2, 1, 0], [2, 4, 5, 0, 3, 1]] {
        let table = 1_873_058;
        let mut bytes = split_wim_fixture();
        bytes.resize(table + 300 + 798, 0);
        bytes[16..20].copy_from_slice(&0x0004_0082u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&32768u32.to_le_bytes());
        bytes[48..148].fill(0);
        let mut resource = |at: usize, (offset, stored, original, flags): (u64, u64, u64, u8)| {
            bytes[at..at + 8].copy_from_slice(&(stored | (u64::from(flags) << 56)).to_le_bytes());
            bytes[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
            bytes[at + 16..at + 24].copy_from_slice(&original.to_le_bytes());
        };
        resource(48, (table as u64, 300, 300, 2));
        resource(72, (table as u64 + 300, 798, 798, 2));
        for (index, &id) in order.iter().enumerate() {
            resource(table + index * 50, descriptors[id]);
        }
        for index in 0..order.len() {
            let at = table + index * 50 + 24;
            bytes[at..at + 2].copy_from_slice(&1u16.to_le_bytes());
        }

        let mut source = file(&bytes);
        for (limit, expected) in [
            (
                10 << 20,
                vec![vec![
                    (5, 1_872_752),
                    (0, 208),
                    (2, 621_182),
                    (3, 1_001_852),
                    (4, 1_272_378),
                    (1, 1_462_752),
                ]],
            ),
            (
                1 << 20,
                vec![
                    vec![(5, 1_031_182), (0, 208), (1, 621_182)],
                    vec![(2, 208), (3, 380_878), (4, 651_404)],
                ],
            ),
            (
                3 << 19,
                vec![
                    vec![(5, 1_411_852), (0, 208), (2, 621_182), (1, 1_001_852)],
                    vec![(3, 208), (4, 270_734)],
                ],
            ),
        ] {
            source.seek(SeekFrom::Start(123)).unwrap();
            let parts = flintusk_image::plan_wim_split(&mut source, limit).unwrap();
            assert_eq!(source.stream_position().unwrap(), 123);
            assert_eq!(parts.len(), expected.len());
            for (part, expected) in parts.iter().zip(expected) {
                let actual: Vec<_> = part
                    .resources
                    .iter()
                    .map(|r| {
                        (
                            r.lookup_index,
                            r.destination_offset,
                            (
                                r.resource.offset,
                                r.resource.stored_size,
                                r.resource.original_size,
                                r.resource.flags,
                            ),
                        )
                    })
                    .collect();
                let expected: Vec<_> = expected
                    .into_iter()
                    .map(|(id, offset)| {
                        (
                            order.iter().position(|&i| i == id).unwrap() as u64,
                            offset,
                            descriptors[id],
                        )
                    })
                    .collect();
                assert_eq!(actual, expected);
            }
            source.rewind().unwrap();
            let mut actual_bytes = Vec::new();
            source.read_to_end(&mut actual_bytes).unwrap();
            assert_eq!(actual_bytes, bytes);
        }
    }
}

#[test]
fn wim_split_preserves_metadata_lookup_order() {
    let bytes = ordered_wim_fixture(&[6, 4, 5, 0]);
    let parts = flintusk_image::plan_wim_split(&mut file(&bytes), 10 << 20).unwrap();
    let actual: Vec<_> = parts[0]
        .resources
        .iter()
        .map(|r| (r.lookup_index, r.destination_offset))
        .collect();
    assert_eq!(actual, [(0, 810_208), (2, 810_240), (3, 208), (1, 620_208)]);
}

#[test]
fn install_wim_split_missing_path() {
    let sources = record(b"SOURCES", 20, 2048, 2);
    for bytes in [
        windows_fixture(&[], &[]),
        windows_fixture(&[sources], &[record(b"BOOT.WIM;1", 22, 16, 0)]),
    ] {
        assert_eq!(install_split_result(&bytes, 346).unwrap(), None);
    }
}

#[test]
fn install_wim_split_rejects_malformed_input() {
    use std::io::ErrorKind::InvalidData;
    let valid = split_wim_fixture();
    for (offset, value) in [(0, b'X'), (2052, 2), (2035, 0x80), (2037, 0xff)] {
        let mut wim = valid.clone();
        wim[offset] = value;
        for fragmented in [false, true] {
            assert_eq!(
                install_split_result(&split_iso_fixture(&wim, fragmented), 346)
                    .unwrap_err()
                    .kind(),
                InvalidData
            );
        }
    }
    let mut bytes = split_iso_fixture(&valid, true);
    // Remove the final extent record, leaving an unterminated section chain.
    let final_record = 20 * SECTOR + 68 + record(b"INSTALL.WIM;1", 26, 2048, 128).len();
    bytes[final_record..21 * SECTOR].fill(0);
    assert_eq!(
        install_split_result(&bytes, 346).unwrap_err().kind(),
        InvalidData
    );
    let empty = windows_fixture(
        &[record(b"SOURCES", 20, 2048, 2)],
        &[record(b"INSTALL.WIM;1", 22, 0, 0)],
    );
    assert_eq!(
        install_split_result(&empty, 346).unwrap_err().kind(),
        InvalidData
    );
}
