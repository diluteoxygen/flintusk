use std::io;

const SECTOR_SIZE: u64 = 512;
const RESERVED_SECTORS: u16 = 32;
const FAT_COUNT: u8 = 2;
const ENTRIES_PER_SECTOR: u64 = SECTOR_SIZE / 4;
const MIN_CLUSTERS: u64 = 65_525;
const MAX_CLUSTERS: u64 = 0x0fff_ffee;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fat32Layout {
    pub total_sectors: u32,
    pub reserved_sectors: u16,
    pub fat_count: u8,
    pub sectors_per_cluster: u8,
    pub sectors_per_fat: u32,
    pub first_data_sector: u32,
    pub cluster_count: u32,
}

/// Size a FAT32 filesystem within a partition of the given capacity in bytes.
/// Sector offsets are partition-relative. Uses the smallest power-of-two cluster
/// size (up to 32 KiB) that keeps the number of data clusters within FAT32 limits.
pub fn fat32_layout(capacity: u64) -> io::Result<Fat32Layout> {
    if !capacity.is_multiple_of(SECTOR_SIZE) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "partition capacity must be a multiple of 512 bytes",
        ));
    }
    let total_sectors = u32::try_from(capacity / SECTOR_SIZE).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "partition exceeds FAT32 sector limit",
        )
    })?;
    // Widen the validated 32-bit sector count for all sizing arithmetic.
    let available = u64::from(total_sectors)
        .checked_sub(u64::from(RESERVED_SECTORS))
        .ok_or_else(too_small)?;
    let fat_count = u64::from(FAT_COUNT);
    for sectors_per_cluster in [1u8, 2, 4, 8, 16, 32, 64] {
        let cluster_sectors = u64::from(sectors_per_cluster);
        // Solve entries_per_sector * fat_sectors >=
        // floor((available - fat_count * fat_sectors) / cluster_sectors) + 2.
        let fat_sectors = (available + cluster_sectors + 1)
            .div_ceil(ENTRIES_PER_SECTOR * cluster_sectors + fat_count);
        let data_sectors = available
            .checked_sub(fat_count * fat_sectors)
            .ok_or_else(too_small)?;
        let clusters = data_sectors / cluster_sectors;
        if clusters < MIN_CLUSTERS {
            return Err(too_small());
        }
        if clusters <= MAX_CLUSTERS {
            return Ok(Fat32Layout {
                total_sectors,
                reserved_sectors: RESERVED_SECTORS,
                fat_count: FAT_COUNT,
                sectors_per_cluster,
                sectors_per_fat: fat_sectors as u32,
                first_data_sector: total_sectors - data_sectors as u32,
                cluster_count: clusters as u32,
            });
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "partition exceeds FAT32 cluster limit",
    ))
}

fn too_small() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "partition too small for FAT32")
}
