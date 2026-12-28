use flintusk_image::build_mbr;
use std::io::{ErrorKind, Read, Seek, Write};

const SECTOR: u64 = 512;
const START: u64 = 2048;
const MIN_FAT32_SECTORS: u64 = 32 + 2 * 512 + 65_525;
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
    assert_layout(START + MIN_FAT32_SECTORS);
    assert_layout(MAX_SECTORS);
}

#[test]
fn rejects_single_sector_partition() {
    assert_eq!(
        build_mbr((START + 1) * SECTOR).err().map(|err| err.kind()),
        Some(ErrorKind::InvalidInput)
    );
}

#[test]
fn rejects_partition_one_sector_below_fat32_minimum() {
    assert_eq!(
        build_mbr((START + MIN_FAT32_SECTORS - 1) * SECTOR)
            .err()
            .map(|err| err.kind()),
        Some(ErrorKind::InvalidInput)
    );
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
        (START + MIN_FAT32_SECTORS) * SECTOR - 1,
        (START + MIN_FAT32_SECTORS) * SECTOR + 1,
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

const DISK_GUID: [u8; 16] = *b"disk-guid-bytes!";
const PARTITION_GUID: [u8; 16] = *b"part-guid-bytes!";
const MIN_GPT_SECTORS: u64 = START + 34;

fn read_at<const N: usize>(file: &mut std::fs::File, lba: u64) -> [u8; N] {
    file.seek(std::io::SeekFrom::Start(lba * SECTOR)).unwrap();
    let mut bytes = [0; N];
    file.read_exact(&mut bytes).unwrap();
    bytes
}

fn assert_gpt(sectors: u64) {
    use flintusk_image::build_gpt;
    use std::io::SeekFrom;

    let layout = build_gpt(sectors * SECTOR, DISK_GUID, PARTITION_GUID).unwrap();
    let mut file = tempfile::tempfile().unwrap();
    file.set_len(sectors * SECTOR).unwrap();
    file.write_all(&layout.protective_mbr).unwrap();
    file.write_all(&layout.primary_header).unwrap();
    file.write_all(&layout.partition_array).unwrap();
    file.seek(SeekFrom::Start(layout.backup_array_lba * SECTOR))
        .unwrap();
    file.write_all(&layout.partition_array).unwrap();
    file.write_all(&layout.backup_header).unwrap();
    assert_eq!(file.metadata().unwrap().len(), sectors * SECTOR);
    assert_eq!(layout.backup_array_lba, sectors - 33);

    let mbr = read_at::<512>(&mut file, 0);
    assert_eq!(&mbr[..446], &[0; 446]);
    assert_eq!(&mbr[446..454], &[0, 0, 2, 0, 0xee, 0xff, 0xff, 0xff]);
    assert_eq!(&mbr[454..458], &1u32.to_le_bytes());
    assert_eq!(&mbr[458..462], &((sectors - 1) as u32).to_le_bytes());
    assert_eq!(&mbr[462..510], &[0; 48]);
    assert_eq!(&mbr[510..], &[0x55, 0xaa]);

    let primary_array = read_at::<16384>(&mut file, 2);
    let backup_array = read_at::<16384>(&mut file, sectors - 33);
    assert_eq!(primary_array, backup_array);
    assert_eq!(
        &primary_array[..16],
        &[
            0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0, 0xa0, 0xc9, 0x3e, 0xc9,
            0x3b
        ]
    );
    assert_eq!(&primary_array[16..32], &PARTITION_GUID);
    assert_eq!(&primary_array[32..40], &START.to_le_bytes());
    assert_eq!(&primary_array[40..48], &(sectors - 34).to_le_bytes());
    assert!(primary_array[48..].iter().all(|&byte| byte == 0));

    assert_gpt_headers(
        sectors,
        read_at(&mut file, 1),
        read_at(&mut file, sectors - 1),
        &primary_array,
    );
}

fn assert_gpt_headers(sectors: u64, primary: [u8; 512], backup: [u8; 512], entries: &[u8]) {
    for (mut header, current, alternate, table) in [
        (primary, 1, sectors - 1, 2),
        (backup, sectors - 1, 1, sectors - 33),
    ] {
        assert_eq!(&header[..8], b"EFI PART");
        assert_eq!(&header[8..12], &0x0001_0000u32.to_le_bytes());
        assert_eq!(&header[12..16], &92u32.to_le_bytes());
        assert_eq!(&header[20..24], &[0; 4]);
        assert_eq!(&header[24..32], &current.to_le_bytes());
        assert_eq!(&header[32..40], &alternate.to_le_bytes());
        assert_eq!(&header[40..48], &34u64.to_le_bytes());
        assert_eq!(&header[48..56], &(sectors - 34).to_le_bytes());
        assert_eq!(&header[56..72], &DISK_GUID);
        assert_eq!(&header[72..80], &table.to_le_bytes());
        assert_eq!(&header[80..84], &128u32.to_le_bytes());
        assert_eq!(&header[84..88], &128u32.to_le_bytes());
        assert_eq!(&header[88..92], &crc32fast::hash(entries).to_le_bytes());
        assert!(header[92..].iter().all(|&byte| byte == 0));
        let checksum = u32::from_le_bytes(header[16..20].try_into().unwrap());
        header[16..20].fill(0);
        assert_eq!(checksum, crc32fast::hash(&header[..92]));
    }
}

#[test]
fn gpt_efi_partition_and_mirrored_metadata() {
    assert_gpt(128 * 1024 * 1024 / SECTOR);
    assert_gpt(MIN_GPT_SECTORS);
}

#[test]
fn gpt_invalid_capacities() {
    use flintusk_image::build_gpt;
    for capacity in [
        0,
        SECTOR,
        (MIN_GPT_SECTORS - 1) * SECTOR,
        MIN_GPT_SECTORS * SECTOR - 1,
        MIN_GPT_SECTORS * SECTOR + 1,
        u64::MAX,
    ] {
        assert_eq!(
            build_gpt(capacity, DISK_GUID, PARTITION_GUID)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
    }
}

#[test]
fn gpt_rejects_zero_disk_guid() {
    use flintusk_image::build_gpt;
    assert_eq!(
        build_gpt(MIN_GPT_SECTORS * SECTOR, [0; 16], PARTITION_GUID)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
}

#[test]
fn gpt_rejects_zero_partition_guid() {
    use flintusk_image::build_gpt;
    assert_eq!(
        build_gpt(MIN_GPT_SECTORS * SECTOR, DISK_GUID, [0; 16])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
}

#[test]
fn gpt_rejects_both_zero_guids() {
    use flintusk_image::build_gpt;
    assert_eq!(
        build_gpt(MIN_GPT_SECTORS * SECTOR, [0; 16], [0; 16])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
}

#[test]
fn gpt_protective_mbr_saturation_boundary() {
    use flintusk_image::build_gpt;

    let limit = u64::from(u32::MAX);
    for sectors in [limit, limit + 1, limit + 2] {
        let layout = build_gpt(sectors * SECTOR, DISK_GUID, PARTITION_GUID).unwrap();
        let length = u32::from_le_bytes(layout.protective_mbr[458..462].try_into().unwrap());
        assert_eq!(
            u64::from(length),
            (sectors - 1).min(limit),
            "{sectors} sectors"
        );
        assert_eq!(layout.backup_array_lba, sectors - 33);
        assert_gpt_headers(
            sectors,
            layout.primary_header,
            layout.backup_header,
            &layout.partition_array,
        );
    }
}

#[test]
fn gpt_large_capacity_saturates_protective_mbr() {
    use flintusk_image::build_gpt;
    let sectors = u64::MAX / SECTOR;
    let layout = build_gpt(sectors * SECTOR, DISK_GUID, PARTITION_GUID).unwrap();
    assert_eq!(&layout.protective_mbr[458..462], &u32::MAX.to_le_bytes());
    assert_eq!(&layout.backup_header[24..32], &(sectors - 1).to_le_bytes());
    assert_eq!(layout.backup_array_lba, sectors - 33);
    assert_eq!(
        &layout.partition_array[40..48],
        &(sectors - 34).to_le_bytes()
    );
}
