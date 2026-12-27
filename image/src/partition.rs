use std::io;

pub(crate) mod disk;

const SECTOR_SIZE: u64 = 512;
const START_LBA: u32 = 2048;

/// Build an MBR sector for a single FAT32 LBA partition starting at 1 MiB.
/// The partition occupies all remaining sectors. Capacity is in bytes.
pub fn build_mbr(capacity: u64) -> io::Result<[u8; 512]> {
    if !capacity.is_multiple_of(SECTOR_SIZE) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "capacity must be a multiple of 512 bytes",
        ));
    }
    let sectors = capacity / SECTOR_SIZE;
    if sectors <= u64::from(START_LBA) || sectors > u64::from(u32::MAX) + 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "capacity is outside MBR addressable partition bounds",
        ));
    }
    let partition_capacity = (sectors - u64::from(START_LBA)) * SECTOR_SIZE;
    let length = crate::fat32_layout(partition_capacity)?.total_sectors;
    let mut mbr = [0; 512];
    let entry = &mut mbr[446..462];
    // Saturate legacy CHS fields; this partition is addressed by LBA.
    entry[1..4].copy_from_slice(&[0xfe, 0xff, 0xff]);
    entry[4] = 0x0c;
    entry[5..8].copy_from_slice(&[0xfe, 0xff, 0xff]);
    entry[8..12].copy_from_slice(&START_LBA.to_le_bytes());
    entry[12..16].copy_from_slice(&length.to_le_bytes());
    mbr[510..].copy_from_slice(&[0x55, 0xaa]);
    Ok(mbr)
}

const GPT_ENTRY_COUNT: u32 = 128;
const GPT_ENTRY_SIZE: u32 = 128;
const GPT_ARRAY_BYTES: usize = (GPT_ENTRY_COUNT * GPT_ENTRY_SIZE) as usize;
const GPT_ARRAY_SECTORS: u64 = GPT_ARRAY_BYTES as u64 / SECTOR_SIZE;
const GPT_PRIMARY_ARRAY_LBA: u64 = 2;
const GPT_FIRST_USABLE_LBA: u64 = GPT_PRIMARY_ARRAY_LBA + GPT_ARRAY_SECTORS;
const GPT_HEADER_SIZE: usize = 92;
const EFI_SYSTEM_GUID: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];

#[derive(Debug)]
pub struct GptLayout {
    pub protective_mbr: [u8; 512],
    pub primary_header: [u8; 512],
    /// Identical primary and backup partition arrays, starting at LBA 2 and
    /// `backup_array_lba` respectively.
    pub partition_array: [u8; GPT_ARRAY_BYTES],
    pub backup_array_lba: u64,
    pub backup_header: [u8; 512],
}

/// Build GPT metadata for one EFI System Partition starting at 1 MiB and
/// ending at the last usable LBA. Capacity is in bytes, with 512-byte sectors.
/// Supply nonzero GUIDs in GPT on-disk byte order (the first three fields little-endian).
/// The backup header immediately follows the backup array.
pub fn build_gpt(
    capacity: u64,
    disk_guid: [u8; 16],
    partition_guid: [u8; 16],
) -> io::Result<GptLayout> {
    let sectors = capacity / SECTOR_SIZE;
    if !capacity.is_multiple_of(SECTOR_SIZE)
        || sectors < u64::from(START_LBA) + GPT_ARRAY_SECTORS + 2
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "capacity must be sector-aligned and fit GPT metadata and partition",
        ));
    }
    if disk_guid == [0; 16] || partition_guid == [0; 16] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "disk and partition GUIDs must be nonzero",
        ));
    }
    let backup_header_lba = sectors - 1;
    let backup_array_lba = backup_header_lba - GPT_ARRAY_SECTORS;
    let last_usable_lba = backup_array_lba - 1;

    let mut protective_mbr = [0; 512];
    let entry = &mut protective_mbr[446..462];
    entry[..8].copy_from_slice(&[0, 0, 2, 0, 0xee, 0xff, 0xff, 0xff]);
    entry[8..12].copy_from_slice(&1u32.to_le_bytes());
    let length = (sectors - 1).min(u64::from(u32::MAX)) as u32;
    entry[12..16].copy_from_slice(&length.to_le_bytes());
    protective_mbr[510..].copy_from_slice(&[0x55, 0xaa]);

    let mut partition_array = [0; GPT_ARRAY_BYTES];
    partition_array[..16].copy_from_slice(&EFI_SYSTEM_GUID);
    partition_array[16..32].copy_from_slice(&partition_guid);
    partition_array[32..40].copy_from_slice(&u64::from(START_LBA).to_le_bytes());
    partition_array[40..48].copy_from_slice(&last_usable_lba.to_le_bytes());
    let array_crc = crc32fast::hash(&partition_array);

    Ok(GptLayout {
        protective_mbr,
        primary_header: gpt_header(
            1,
            backup_header_lba,
            GPT_PRIMARY_ARRAY_LBA,
            last_usable_lba,
            disk_guid,
            array_crc,
        ),
        partition_array,
        backup_array_lba,
        backup_header: gpt_header(
            backup_header_lba,
            1,
            backup_array_lba,
            last_usable_lba,
            disk_guid,
            array_crc,
        ),
    })
}

fn gpt_header(
    current_lba: u64,
    alternate_lba: u64,
    array_lba: u64,
    last_usable_lba: u64,
    disk_guid: [u8; 16],
    array_crc: u32,
) -> [u8; 512] {
    let mut header = [0; 512];
    header[..8].copy_from_slice(b"EFI PART");
    header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    header[12..16].copy_from_slice(&(GPT_HEADER_SIZE as u32).to_le_bytes());
    header[24..32].copy_from_slice(&current_lba.to_le_bytes());
    header[32..40].copy_from_slice(&alternate_lba.to_le_bytes());
    header[40..48].copy_from_slice(&GPT_FIRST_USABLE_LBA.to_le_bytes());
    header[48..56].copy_from_slice(&last_usable_lba.to_le_bytes());
    header[56..72].copy_from_slice(&disk_guid);
    header[72..80].copy_from_slice(&array_lba.to_le_bytes());
    header[80..84].copy_from_slice(&GPT_ENTRY_COUNT.to_le_bytes());
    header[84..88].copy_from_slice(&GPT_ENTRY_SIZE.to_le_bytes());
    header[88..92].copy_from_slice(&array_crc.to_le_bytes());
    let header_crc = crc32fast::hash(&header[..GPT_HEADER_SIZE]);
    header[16..20].copy_from_slice(&header_crc.to_le_bytes());
    header
}
