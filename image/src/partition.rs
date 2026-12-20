use std::io;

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
    let length = (sectors - u64::from(START_LBA)) as u32;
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
