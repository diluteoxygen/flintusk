use flintusk_image::fat32_layout;
use std::io::ErrorKind;

const SECTOR: u64 = 512;
const MIN_CLUSTERS: u64 = 65_525;
const MAX_CLUSTERS: u64 = 0x0fff_ffee;
const MIN_SECTORS: u64 = 32 + 2 * 512 + MIN_CLUSTERS;

fn assert_layout(sectors: u64) {
    let layout = fat32_layout(sectors * SECTOR).unwrap();
    let cluster_sectors = u64::from(layout.sectors_per_cluster);
    let fat_sectors = u64::from(layout.sectors_per_fat);
    let clusters = u64::from(layout.cluster_count);
    assert_eq!(u64::from(layout.total_sectors), sectors);
    assert_eq!(layout.reserved_sectors, 32);
    assert_eq!(layout.fat_count, 2);
    assert!(cluster_sectors.is_power_of_two() && cluster_sectors <= 64);
    assert!((MIN_CLUSTERS..=MAX_CLUSTERS).contains(&clusters));
    let data_start = 32 + 2 * fat_sectors;
    assert_eq!(u64::from(layout.first_data_sector), data_start);
    assert_eq!(clusters, (sectors - data_start) / cluster_sectors);
    assert!(fat_sectors * SECTOR / 4 >= clusters + 2);
    let clusters_with_smaller_fat = (sectors - data_start + 2) / cluster_sectors;
    assert!((fat_sectors - 1) * SECTOR / 4 < clusters_with_smaller_fat + 2);
}

#[test]
fn smallest_valid_partition() {
    let layout = fat32_layout(MIN_SECTORS * SECTOR).unwrap();
    assert_eq!(layout.sectors_per_cluster, 1);
    assert_eq!(layout.sectors_per_fat, 512);
    assert_eq!(u64::from(layout.cluster_count), MIN_CLUSTERS);
    assert_layout(MIN_SECTORS);
}

#[test]
fn invalid_partition_sizes() {
    for capacity in [
        0,
        1,
        SECTOR,
        32 * SECTOR,
        (MIN_SECTORS - 1) * SECTOR,
        MIN_SECTORS * SECTOR - 1,
        MIN_SECTORS * SECTOR + 1,
        (u64::from(u32::MAX) + 1) * SECTOR,
        u64::MAX / SECTOR * SECTOR,
        u64::MAX,
    ] {
        assert_eq!(
            fat32_layout(capacity).unwrap_err().kind(),
            ErrorKind::InvalidInput,
            "capacity {capacity}"
        );
    }
}

#[test]
fn larger_partitions() {
    for sectors in [
        MIN_SECTORS + 1,
        128 * 1024 * 1024 / SECTOR,
        4 * 1024 * 1024 * 1024 / SECTOR,
        32 * 1024 * 1024 * 1024 / SECTOR,
        128 * 1024 * 1024 * 1024 / SECTOR,
        256 * 1024 * 1024 * 1024 / SECTOR,
        u64::from(u32::MAX),
    ] {
        assert_layout(sectors);
    }
}

#[test]
fn cluster_limit_changes_cluster_size() {
    let last_single_sector_cluster = 32 + 2 * (MAX_CLUSTERS + 2).div_ceil(128) + MAX_CLUSTERS;
    let layout = fat32_layout(last_single_sector_cluster * SECTOR).unwrap();
    assert_eq!(layout.sectors_per_cluster, 1);
    assert_eq!(u64::from(layout.cluster_count), MAX_CLUSTERS);
    let layout = fat32_layout((last_single_sector_cluster + 1) * SECTOR).unwrap();
    assert_eq!(layout.sectors_per_cluster, 2);
    assert_layout(last_single_sector_cluster);
    assert_layout(last_single_sector_cluster + 1);
}
