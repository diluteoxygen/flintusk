#[path = "support/virtual_file.rs"]
mod virtual_file;

use flintusk_image::fat32_layout;
use std::io::ErrorKind;
use virtual_file::VirtualFile;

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

#[test]
fn formats_minimum_partition() {
    assert_formatted_partition(false);
}

#[test]
fn formats_with_shared_cursor_interference() {
    assert_formatted_partition(true);
}

fn assert_formatted_partition(interfere: bool) {
    use flintusk_image::format_fat32;
    use std::io::{Seek, SeekFrom};
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, Ordering};

    let offset = 2048 * SECTOR;
    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(offset + capacity + SECTOR);
    let layout = if interfere {
        let mut clone = file.try_clone().unwrap();
        let ready = Barrier::new(2);
        let finished = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                clone.seek(SeekFrom::Start(0)).unwrap();
                ready.wait();
                while !finished.load(Ordering::Relaxed) {
                    clone.seek(SeekFrom::Start(0)).unwrap();
                    clone.seek(SeekFrom::End(0)).unwrap();
                }
            });
            ready.wait();
            let result = format_fat32(&mut file, offset, capacity);
            finished.store(true, Ordering::Relaxed);
            result
        })
    } else {
        format_fat32(&mut file, offset, capacity)
    }
    .unwrap();
    assert_eq!(layout, fat32_layout(capacity).unwrap());

    let boot = read_at(&mut file, offset, 512);
    assert_eq!(&boot[510..], &[0x55, 0xaa]);
    assert_eq!(&boot[11..13], &512u16.to_le_bytes());
    assert_eq!(boot[13], 1);
    assert_eq!(&boot[14..16], &32u16.to_le_bytes());
    assert_eq!(boot[16], 2);
    assert_eq!(&boot[17..21], &[0; 4]);
    assert_eq!(boot[21], 0xf8);
    assert_eq!(&boot[22..24], &[0; 2]);
    assert_eq!(&boot[28..32], &2048u32.to_le_bytes());
    assert_eq!(&boot[32..36], &(MIN_SECTORS as u32).to_le_bytes());
    assert_eq!(&boot[36..40], &512u32.to_le_bytes());
    assert_eq!(&boot[40..44], &[0; 4]);
    assert_eq!(&boot[44..48], &2u32.to_le_bytes());
    assert_eq!(&boot[48..50], &1u16.to_le_bytes());
    assert_eq!(&boot[50..52], &6u16.to_le_bytes());
    assert_eq!(boot[66], 0x29);
    assert_eq!(&boot[82..90], b"FAT32   ");
    assert_eq!(read_at(&mut file, offset + 6 * SECTOR, 512), boot);

    let info = read_at(&mut file, offset + SECTOR, 512);
    assert_eq!(&info[..4], &0x4161_5252u32.to_le_bytes());
    assert_eq!(&info[484..488], &0x6141_7272u32.to_le_bytes());
    assert_eq!(&info[488..492], &65_524u32.to_le_bytes());
    assert_eq!(&info[492..496], &3u32.to_le_bytes());
    assert_eq!(&info[508..], &0xaa55_0000u32.to_le_bytes());
    assert_eq!(read_at(&mut file, offset + 7 * SECTOR, 512), info);

    let fat_len = 512 * 512;
    let fat = read_at(&mut file, offset + 32 * SECTOR, fat_len);
    assert_eq!(fat, read_at(&mut file, offset + 544 * SECTOR, fat_len));
    assert_eq!(&fat[..4], &0x0fff_fff8u32.to_le_bytes());
    assert_eq!(&fat[4..8], &0x0fff_ffffu32.to_le_bytes());
    assert_eq!(&fat[8..12], &0x0fff_ffffu32.to_le_bytes());
    assert!(fat[12..].iter().all(|&byte| byte == 0));
    assert_eq!(
        read_at(&mut file, offset + 1056 * SECTOR, 512),
        vec![0; 512]
    );

    assert!(
        read_at(&mut file, 0, offset as usize)
            .iter()
            .all(|&byte| byte == 0xa5)
    );
    assert_eq!(
        read_at(&mut file, offset + 1057 * SECTOR, 512),
        vec![0xa5; 512]
    );
    assert_eq!(read_at(&mut file, offset + capacity, 512), vec![0xa5; 512]);
    assert_eq!(file.metadata().unwrap().len(), offset + capacity + SECTOR);
}

#[test]
fn invalid_format_leaves_file_unchanged() {
    use flintusk_image::format_fat32;

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    for (offset, length) in [
        (0, capacity - SECTOR),
        (1, capacity),
        (0, capacity - 1),
        (0, capacity + 1),
        (3 * SECTOR, capacity),
        (u64::MAX - SECTOR + 1, capacity),
        (0, (u64::from(u32::MAX) + 1) * SECTOR),
    ] {
        assert_eq!(
            format_fat32(&mut file, offset, length).unwrap_err().kind(),
            ErrorKind::InvalidInput,
            "offset {offset}, length {length}"
        );
        assert_eq!(file.metadata().unwrap().len(), size);
        assert!(
            read_at(&mut file, 0, size as usize)
                .iter()
                .all(|&byte| byte == 0xa5)
        );
    }
}

#[test]
fn append_mode_leaves_file_unchanged() {
    use flintusk_image::format_fat32;
    use std::fs::OpenOptions;
    use std::io::Write;

    let offset = SECTOR;
    let capacity = MIN_SECTORS * SECTOR;
    let size = offset + capacity + SECTOR;
    let original = vec![0xa5; size as usize];
    let mut target = tempfile::NamedTempFile::new().unwrap();
    target.write_all(&original).unwrap();
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .open(target.path())
        .unwrap();

    let result = format_fat32(&mut file, offset, capacity);
    assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidInput);
    assert_eq!(file.metadata().unwrap().len(), size);
    assert!(std::fs::read(target.path()).unwrap() == original);
}

fn fixture(size: u64) -> std::fs::File {
    use std::io::Write;
    let mut file = tempfile::tempfile().unwrap();
    let buffer = [0xa5; 64 * 1024];
    let mut remaining = size;
    while remaining > 0 {
        let chunk = remaining.min(buffer.len() as u64) as usize;
        file.write_all(&buffer[..chunk]).unwrap();
        remaining -= chunk as u64;
    }
    file
}

fn read_at(file: &mut std::fs::File, offset: u64, length: usize) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(offset)).unwrap();
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes).unwrap();
    bytes
}

#[test]
fn data_writer_rejects_invalid_regions() {
    use flintusk_image::Fat32DataWriter;

    let mut file = fixture(3 * SECTOR);
    for (offset, capacity) in [
        (3 * SECTOR + 1, 0),
        (2 * SECTOR, SECTOR + 1),
        (1, u64::MAX),
        (u64::MAX, 1),
    ] {
        assert_eq!(
            Fat32DataWriter::new(&file, offset, capacity)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
    }
    assert_eq!(read_at(&mut file, 0, 1536), vec![0xa5; 1536]);
    assert_eq!(file.metadata().unwrap().len(), 3 * SECTOR);
}

#[test]
fn data_writer_enforces_capacity() {
    use flintusk_image::Fat32DataWriter;
    use std::io::{Seek, SeekFrom, Write};

    let mut file = fixture(3 * SECTOR);
    let mut clone = file.try_clone().unwrap();
    let mut writer = Fat32DataWriter::new(&file, SECTOR, SECTOR).unwrap();
    writer.write_all(&[0x11; 100]).unwrap();
    assert_eq!(
        writer.write(&[0x22; 413]).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(read_at(&mut clone, SECTOR + 100, 412), vec![0xa5; 412]);
    clone.seek(SeekFrom::Start(0)).unwrap();
    writer.write_all(&[0x33; 412]).unwrap();
    assert_eq!(writer.write(&[]).unwrap(), 0);
    assert_eq!(
        writer.write(&[0]).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    writer.flush().unwrap();

    assert_eq!(read_at(&mut file, 0, 512), vec![0xa5; 512]);
    assert_eq!(read_at(&mut file, SECTOR, 100), vec![0x11; 100]);
    assert_eq!(read_at(&mut file, SECTOR + 100, 412), vec![0x33; 412]);
    assert_eq!(read_at(&mut file, 2 * SECTOR, 512), vec![0xa5; 512]);
    assert_eq!(file.metadata().unwrap().len(), 3 * SECTOR);
}

#[test]
fn data_writer_rejects_append_mode() {
    use flintusk_image::Fat32DataWriter;
    use std::fs::OpenOptions;
    use std::io::Write;

    let mut target = tempfile::NamedTempFile::new().unwrap();
    target.write_all(&[0xa5; 1024]).unwrap();
    let file = OpenOptions::new().append(true).open(target.path()).unwrap();
    assert_eq!(
        Fat32DataWriter::new(&file, 0, SECTOR).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(std::fs::read(target.path()).unwrap(), vec![0xa5; 1024]);
}

#[test]
fn data_writer_copies_iso_file() {
    use flintusk_image::{Fat32DataWriter, IsoEntry, copy_iso_file};
    use std::io::{Cursor, Seek};

    let payload: Vec<u8> = (0..(2 * 64 * 1024 + 17)).map(|i| (i % 251) as u8).collect();
    let (iso, start) = iso_fixture(&payload);

    for capacity in [0, payload.len() as u64] {
        let mut source = Cursor::new(&iso);
        source.set_position(123);
        let entry = IsoEntry {
            name: "BOOTX64.EFI;1".into(),
            offset_bytes: start,
            size_bytes: capacity,
            is_dir: false,
        };
        let mut file = fixture(2 * SECTOR + capacity);
        let mut writer = Fat32DataWriter::new(&file, SECTOR, capacity).unwrap();
        assert_eq!(
            copy_iso_file(&mut source, &entry, &mut writer).unwrap(),
            capacity
        );
        assert_eq!(source.stream_position().unwrap(), 123);
        assert_eq!(read_at(&mut file, 0, 512), vec![0xa5; 512]);
        assert_eq!(
            read_at(&mut file, SECTOR, capacity as usize),
            payload[..capacity as usize]
        );
        assert_eq!(read_at(&mut file, SECTOR + capacity, 512), vec![0xa5; 512]);
        assert_eq!(file.metadata().unwrap().len(), 2 * SECTOR + capacity);
    }
}

#[test]
fn data_writer_rejects_iso_file_overflow_after_first_chunk() {
    use flintusk_image::{Fat32DataWriter, IsoEntry, copy_iso_file};
    use std::io::{Cursor, Seek};

    let capacity = 65_536;
    let payload: Vec<u8> = (0..65_537).map(|i| (i % 251) as u8).collect();
    let (iso, start) = iso_fixture(&payload);
    let mut source = Cursor::new(&iso);
    source.set_position(123);
    let entry = IsoEntry {
        name: "BOOTX64.EFI;1".into(),
        offset_bytes: start,
        size_bytes: payload.len() as u64,
        is_dir: false,
    };
    let mut file = fixture(2 * SECTOR + capacity);
    let mut writer = Fat32DataWriter::new(&file, SECTOR, capacity).unwrap();
    assert_eq!(
        copy_iso_file(&mut source, &entry, &mut writer)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(source.stream_position().unwrap(), 123);
    assert_eq!(read_at(&mut file, 0, 512), vec![0xa5; 512]);
    assert_eq!(
        read_at(&mut file, SECTOR, capacity as usize),
        payload[..capacity as usize]
    );
    assert_eq!(read_at(&mut file, SECTOR + capacity, 512), vec![0xa5; 512]);
    assert_eq!(file.metadata().unwrap().len(), 2 * SECTOR + capacity);
}

fn iso_fixture(payload: &[u8]) -> (Vec<u8>, u64) {
    const ISO_SECTOR: usize = 2048;
    let start = 19 * ISO_SECTOR;
    let sectors = (start + payload.len()).div_ceil(ISO_SECTOR);
    let mut iso = vec![0; sectors * ISO_SECTOR];
    let pvd = &mut iso[16 * ISO_SECTOR..17 * ISO_SECTOR];
    pvd[..7].copy_from_slice(b"\x01CD001\x01");
    pvd[80..84].copy_from_slice(&(sectors as u32).to_le_bytes());
    pvd[84..88].copy_from_slice(&(sectors as u32).to_be_bytes());
    for (offset, value) in [(120, 1u16), (124, 1), (128, ISO_SECTOR as u16)] {
        pvd[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
        pvd[offset + 2..offset + 4].copy_from_slice(&value.to_be_bytes());
    }
    let root = &mut pvd[156..190];
    root[0] = 34;
    root[2..6].copy_from_slice(&18u32.to_le_bytes());
    root[6..10].copy_from_slice(&18u32.to_be_bytes());
    root[10..14].copy_from_slice(&(ISO_SECTOR as u32).to_le_bytes());
    root[14..18].copy_from_slice(&(ISO_SECTOR as u32).to_be_bytes());
    root[25] = 2;
    root[28..32].copy_from_slice(&[1, 0, 0, 1]);
    root[32] = 1;
    iso[17 * ISO_SECTOR..17 * ISO_SECTOR + 7].copy_from_slice(b"\xffCD001\x01");
    iso[start..start + payload.len()].copy_from_slice(payload);
    (iso, start as u64)
}

#[test]
fn allocates_contiguous_clusters() {
    use flintusk_image::{allocate_fat32, format_fat32};

    let offset = SECTOR;
    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(offset + capacity + SECTOR);
    let layout = format_fat32(&mut file, offset, capacity).unwrap();
    let data = offset + u64::from(layout.first_data_sector) * SECTOR;
    let fat_size = layout.sectors_per_fat as usize * 512;
    let fat_start = offset + 32 * SECTOR;
    let mut expected = read_at(&mut file, 0, data as usize);

    let mut next = 3u32;
    for (size, count) in [
        (0, 0),
        (1, 1),
        (513, 2),
        (512, 1),
        (0, 0),
        (
            u64::from(layout.cluster_count - 5) * SECTOR,
            layout.cluster_count - 5,
        ),
    ] {
        let result = allocate_fat32(&file, offset, capacity, size).unwrap();
        if count == 0 {
            assert!(result.is_none());
        } else {
            let allocation = result.unwrap();
            assert_eq!(allocation.first_cluster, next);
            assert_eq!(allocation.cluster_count, count);
            assert_eq!(allocation.data_offset, data + u64::from(next - 2) * SECTOR);
            assert_eq!(allocation.capacity, u64::from(count) * SECTOR);
            let end = next + count;
            for cluster in next..end {
                let link = if cluster + 1 == end {
                    0x0fff_ffff
                } else {
                    cluster + 1
                };
                for fat in [fat_start as usize, fat_start as usize + fat_size] {
                    let entry = fat + cluster as usize * 4;
                    expected[entry..entry + 4].copy_from_slice(&link.to_le_bytes());
                }
            }
            next = end;
            let free = layout.cluster_count + 2 - next;
            let hint = if free == 0 { u32::MAX } else { next };
            for sector in [1, 7] {
                let info = (offset + sector * SECTOR) as usize;
                expected[info + 488..info + 492].copy_from_slice(&free.to_le_bytes());
                expected[info + 492..info + 496].copy_from_slice(&hint.to_le_bytes());
            }
        }
        assert_eq!(read_at(&mut file, 0, data as usize), expected);
        assert_eq!(read_at(&mut file, data, 512), vec![0; 512]);
        assert!(
            read_at(
                &mut file,
                data + SECTOR,
                (offset + capacity + SECTOR - data - SECTOR) as usize
            )
            .iter()
            .all(|&byte| byte == 0xa5)
        );
        assert_eq!(file.metadata().unwrap().len(), offset + capacity + SECTOR);
    }
    assert_eq!(next, layout.cluster_count + 2);
    assert!(allocate_fat32(&file, offset, capacity, 1).is_err());
    assert!(
        allocate_fat32(&file, offset, capacity, 0)
            .unwrap()
            .is_none()
    );
    assert_eq!(read_at(&mut file, 0, data as usize), expected);
}

#[test]
fn rejected_allocations_preserve_image() {
    use flintusk_image::{allocate_fat32, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let offset = SECTOR;
    let capacity = MIN_SECTORS * SECTOR;
    let size = offset + capacity + SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, offset, capacity).unwrap();
    let original = read_at(&mut file, 0, size as usize);
    for (start, length, request) in [
        (offset, capacity, u64::from(layout.cluster_count) * SECTOR),
        (offset, capacity, u64::MAX),
        (offset + 1, capacity, 1),
        (offset, capacity + 2 * SECTOR, 1),
        (offset, capacity - SECTOR, 1),
        (u64::MAX - SECTOR + 1, capacity, 1),
    ] {
        assert!(allocate_fat32(&file, start, length, request).is_err());
        assert!(read_at(&mut file, 0, size as usize) == original);
    }

    // A nonzero entry in either FAT must prevent allocation of that cluster.
    for fat in [32, 32 + u64::from(layout.sectors_per_fat)] {
        let entry = offset + fat * SECTOR + 4 * 4;
        file.seek(SeekFrom::Start(entry)).unwrap();
        file.write_all(&0x0fff_ffffu32.to_le_bytes()).unwrap();
        let corrupted = read_at(&mut file, 0, size as usize);
        assert!(allocate_fat32(&file, offset, capacity, 2 * SECTOR).is_err());
        assert!(read_at(&mut file, 0, size as usize) == corrupted);
        file.seek(SeekFrom::Start(entry)).unwrap();
        file.write_all(&[0; 4]).unwrap();
    }
    // A disagreement between the FSInfo copies cannot be used as an allocation hint.
    file.seek(SeekFrom::Start(offset + 7 * SECTOR + 492))
        .unwrap();
    file.write_all(&4u32.to_le_bytes()).unwrap();
    let corrupted = read_at(&mut file, 0, size as usize);
    assert!(allocate_fat32(&file, offset, capacity, 1).is_err());
    assert!(read_at(&mut file, 0, size as usize) == corrupted);
}

#[test]
fn root_entry_encodes_short_name_cluster_and_size() {
    use flintusk_image::{allocate_fat32, create_fat32_root_entry, format_fat32};

    let offset = SECTOR;
    let capacity = (MIN_SECTORS + 32) * SECTOR;
    let size = offset + capacity + SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, offset, capacity).unwrap();
    let root = offset + u64::from(layout.first_data_sector) * SECTOR;
    allocate_fat32(&file, offset, capacity, 65_534 * SECTOR).unwrap();
    let allocation = allocate_fat32(&file, offset, capacity, 513).unwrap();
    // Use a high cluster with both halves of the cluster number nonzero.
    assert_eq!(allocation.unwrap().first_cluster, 65_537);
    let mut expected = read_at(&mut file, 0, size as usize);
    create_fat32_root_entry(&file, offset, capacity, "BOOTX64.EFI", allocation, 513).unwrap();
    create_fat32_root_entry(&file, offset, capacity, "EMPTY", None, 0).unwrap();
    let mut entry = [0; 32];
    entry[..11].copy_from_slice(b"BOOTX64 EFI");
    entry[11] = 0x20;
    entry[20..22].copy_from_slice(&1u16.to_le_bytes());
    entry[26..28].copy_from_slice(&1u16.to_le_bytes());
    entry[28..32].copy_from_slice(&513u32.to_le_bytes());
    expected[root as usize..root as usize + 32].copy_from_slice(&entry);
    entry[..11].copy_from_slice(b"EMPTY      ");
    entry[20..22].fill(0);
    entry[26..28].fill(0);
    entry[28..32].fill(0);
    expected[root as usize + 32..root as usize + 64].copy_from_slice(&entry);
    assert!(read_at(&mut file, 0, size as usize) == expected);
    assert_eq!(file.metadata().unwrap().len(), size);
}

#[test]
fn root_entry_rejects_invalid_names_allocations_and_duplicates() {
    use flintusk_image::{allocate_fat32, create_fat32_root_entry, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let offset = SECTOR;
    let capacity = MIN_SECTORS * SECTOR;
    let size = offset + capacity + SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, offset, capacity).unwrap();
    let allocation = allocate_fat32(&file, offset, capacity, 513)
        .unwrap()
        .unwrap();
    create_fat32_root_entry(&file, offset, capacity, "EXIST.TXT", None, 0).unwrap();
    let original = read_at(&mut file, 0, size as usize);
    for name in [
        "",
        ".TXT",
        "FILE.",
        "TOOLONGXX.TXT",
        "FILE.LONG",
        "file.txt",
        "A B",
        "A/B",
        "A\\B",
        "A..B",
        "A?B",
        "É",
        "EXIST.TXT",
    ] {
        assert!(
            create_fat32_root_entry(&file, offset, capacity, name, Some(allocation), 513).is_err(),
            "{name}"
        );
    }
    for (chain, length) in [
        (None, 1),
        (Some(allocation), 0),
        (Some(allocation), 512),
        (Some(allocation), 1025),
        (Some(allocation), u64::from(u32::MAX) + 1),
        (
            Some(flintusk_image::Fat32Allocation {
                first_cluster: 2,
                ..allocation
            }),
            513,
        ),
        (
            Some(flintusk_image::Fat32Allocation {
                data_offset: allocation.data_offset + SECTOR,
                ..allocation
            }),
            513,
        ),
        (
            Some(flintusk_image::Fat32Allocation {
                capacity: 513,
                ..allocation
            }),
            513,
        ),
        (
            Some(flintusk_image::Fat32Allocation {
                first_cluster: 5,
                data_offset: allocation.data_offset + 2 * SECTOR,
                ..allocation
            }),
            513,
        ),
    ] {
        assert!(
            create_fat32_root_entry(&file, offset, capacity, "NEW.TXT", chain, length).is_err()
        );
    }
    assert!(read_at(&mut file, 0, size as usize) == original);
    // A suffix of a chain is not a separate allocation.
    let suffix = flintusk_image::Fat32Allocation {
        first_cluster: allocation.first_cluster + 1,
        cluster_count: 1,
        data_offset: allocation.data_offset + SECTOR,
        capacity: SECTOR,
    };
    assert!(create_fat32_root_entry(&file, offset, capacity, "SUFFIX", Some(suffix), 1).is_err());
    assert!(read_at(&mut file, 0, size as usize) == original);
    // Corrupt the second FAT's first link.
    let link = offset + (32 + u64::from(layout.sectors_per_fat)) * SECTOR + 12;
    file.seek(SeekFrom::Start(link)).unwrap();
    file.write_all(&[0; 4]).unwrap();
    let corrupt = read_at(&mut file, 0, size as usize);
    assert!(
        create_fat32_root_entry(&file, offset, capacity, "NEW.TXT", Some(allocation), 513).is_err()
    );
    assert!(read_at(&mut file, 0, size as usize) == corrupt);
    file.seek(SeekFrom::Start(link)).unwrap();
    file.write_all(&4u32.to_le_bytes()).unwrap();
    create_fat32_root_entry(&file, offset, capacity, "NEW.TXT", Some(allocation), 513).unwrap();
    let original = read_at(&mut file, 0, size as usize);
    assert!(
        create_fat32_root_entry(&file, offset, capacity, "ALIAS", Some(allocation), 513).is_err()
    );
    assert!(read_at(&mut file, 0, size as usize) == original);
    assert_eq!(file.metadata().unwrap().len(), size);
}

#[test]
fn root_entry_rejects_full_directory() {
    use flintusk_image::{create_fat32_root_entry, format_fat32};

    let offset = SECTOR;
    let capacity = MIN_SECTORS * SECTOR;
    let size = offset + capacity + SECTOR;
    let mut file = fixture(size);
    format_fat32(&mut file, offset, capacity).unwrap();
    for i in 0..16 {
        create_fat32_root_entry(&file, offset, capacity, &format!("F{i}.TXT"), None, 0).unwrap();
    }
    let original = read_at(&mut file, 0, size as usize);
    assert_eq!(
        create_fat32_root_entry(&file, offset, capacity, "FULL.TXT", None, 0)
            .unwrap_err()
            .kind(),
        ErrorKind::StorageFull
    );
    assert!(read_at(&mut file, 0, size as usize) == original);
    assert_eq!(file.metadata().unwrap().len(), size);
}

#[test]
fn root_entry_reuses_deleted_slot_after_duplicate_scan() {
    use flintusk_image::{create_fat32_root_entry, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let offset = SECTOR;
    let capacity = MIN_SECTORS * SECTOR;
    let size = offset + capacity + SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, offset, capacity).unwrap();
    let root = offset + u64::from(layout.first_data_sector) * SECTOR;
    for name in ["FIRST", "SECOND"] {
        create_fat32_root_entry(&file, offset, capacity, name, None, 0).unwrap();
    }
    file.seek(SeekFrom::Start(root)).unwrap();
    file.write_all(&[0xe5]).unwrap();
    let mut expected = read_at(&mut file, 0, size as usize);
    assert_eq!(
        create_fat32_root_entry(&file, offset, capacity, "SECOND", None, 0)
            .unwrap_err()
            .kind(),
        ErrorKind::AlreadyExists
    );
    assert!(read_at(&mut file, 0, size as usize) == expected);
    create_fat32_root_entry(&file, offset, capacity, "FILE-123.ABC", None, 0).unwrap();
    expected[root as usize..root as usize + 11].copy_from_slice(b"FILE-123ABC");
    assert!(read_at(&mut file, 0, size as usize) == expected);
    assert_eq!(file.metadata().unwrap().len(), size);
}

fn extraction_source(payload: &[u8]) -> (std::fs::File, flintusk_image::IsoEntry) {
    use std::io::{Seek, SeekFrom, Write};
    let (iso, start) = iso_fixture(payload);
    let mut source = tempfile::tempfile().unwrap();
    source.write_all(&iso).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();
    let entry = flintusk_image::IsoEntry {
        name: "BOOTX64.EFI;1".into(),
        offset_bytes: start,
        size_bytes: payload.len() as u64,
        is_dir: false,
    };
    (source, entry)
}

fn assert_extraction_bounds(file: &mut std::fs::File, capacity: u64) {
    assert_eq!(read_at(file, 0, 512), vec![0xa5; 512]);
    assert_eq!(read_at(file, SECTOR + capacity, 512), vec![0xa5; 512]);
    assert_eq!(file.metadata().unwrap().len(), capacity + 2 * SECTOR);
}

#[test]
fn extracts_iso_files_into_fat32_root() {
    use flintusk_image::{extract_iso_file_to_fat32, format_fat32};
    use std::io::Seek;

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let mut expected_directory = vec![0; 512];
    let mut next = 3u32;
    for (slot, (name, short, size)) in [
        ("BOOTX64.EFI", b"BOOTX64 EFI", 512),
        ("EMPTY", b"EMPTY      ", 0),
        ("MULTI.BIN", b"MULTI   BIN", 2 * 64 * 1024 + 17),
    ]
    .into_iter()
    .enumerate()
    {
        let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let (mut source, entry) = extraction_source(&payload);
        extract_iso_file_to_fat32(&mut source, &entry, &file, SECTOR, capacity, name).unwrap();
        assert_eq!(source.stream_position().unwrap(), 123);
        let count = (size as u32).div_ceil(512);
        let first = if count == 0 { 0 } else { next };
        let record = &mut expected_directory[slot * 32..(slot + 1) * 32];
        record[..11].copy_from_slice(short);
        record[11] = 0x20;
        record[26..28].copy_from_slice(&(first as u16).to_le_bytes());
        record[28..32].copy_from_slice(&(size as u32).to_le_bytes());
        assert_eq!(read_at(&mut file, root, 512), expected_directory);
        let data = root + u64::from(next - 2) * SECTOR;
        assert_eq!(read_at(&mut file, data, size), payload);
        let padding = size.next_multiple_of(512) - size;
        assert_eq!(
            read_at(&mut file, data + size as u64, padding),
            vec![0; padding]
        );
        assert_eq!(
            read_at(&mut file, data + size as u64 + padding as u64, 512),
            vec![0xa5; 512]
        );
        for fat in [32, 32 + u64::from(layout.sectors_per_fat)] {
            for cluster in next..next + count {
                let link = if cluster + 1 == next + count {
                    0x0fff_ffff
                } else {
                    cluster + 1
                };
                assert_eq!(
                    read_at(&mut file, SECTOR + fat * SECTOR + u64::from(cluster) * 4, 4),
                    link.to_le_bytes()
                );
            }
        }
        next += count;
        for sector in [1, 7] {
            let info = read_at(&mut file, SECTOR + sector * SECTOR + 488, 8);
            assert_eq!(&info[..4], &(layout.cluster_count + 2 - next).to_le_bytes());
            assert_eq!(&info[4..], &next.to_le_bytes());
        }
        assert_extraction_bounds(&mut file, capacity);
    }
}

#[test]
fn extraction_rejects_duplicate_and_insufficient_space_without_writes() {
    use flintusk_image::{allocate_fat32, extract_iso_file_to_fat32, format_fat32};

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let (mut source, entry) = extraction_source(b"payload");
    extract_iso_file_to_fat32(&mut source, &entry, &file, SECTOR, capacity, "FILE").unwrap();
    let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);
    assert_eq!(
        extract_iso_file_to_fat32(&mut source, &entry, &file, SECTOR, capacity, "FILE")
            .unwrap_err()
            .kind(),
        ErrorKind::AlreadyExists
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
    allocate_fat32(
        &file,
        SECTOR,
        capacity,
        u64::from(layout.cluster_count - 2) * SECTOR,
    )
    .unwrap();
    let original = read_at(&mut file, 0, original.len());
    assert_eq!(
        extract_iso_file_to_fat32(&mut source, &entry, &file, SECTOR, capacity, "OTHER")
            .unwrap_err()
            .kind(),
        ErrorKind::StorageFull
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
    assert_extraction_bounds(&mut file, capacity);
}

#[test]
fn extraction_rejects_corrupt_directory_tree_without_writes() {
    use flintusk_image::{create_fat32_directory, extract_iso_file_to_fat32, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
    // Corrupt BOOT's parent reference while leaving the root and FAT intact.
    file.seek(SeekFrom::Start(
        root + u64::from(boot - 2) * SECTOR + 32 + 26,
    ))
    .unwrap();
    file.write_all(&0u16.to_le_bytes()).unwrap();
    let original = read_at(&mut file, 0, size as usize);
    let (mut source, entry) = extraction_source(b"payload");

    assert_eq!(
        extract_iso_file_to_fat32(&mut source, &entry, &file, SECTOR, capacity, "FILE")
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(file.metadata().unwrap().len(), size);
    assert!(read_at(&mut file, 0, original.len()) == original);
}

#[test]
fn extraction_rejects_live_file_chain_boundary_corruption_without_writes() {
    use flintusk_image::{extract_iso_file_to_fat32, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let (mut source, entry) = extraction_source(&[0x42; 513]);
    extract_iso_file_to_fat32(&mut source, &entry, &file, SECTOR, capacity, "FIRST").unwrap();
    extract_iso_file_to_fat32(&mut source, &entry, &file, SECTOR, capacity, "SECOND").unwrap();
    extract_iso_file_to_fat32(&mut source, &entry, &file, SECTOR, capacity, "THIRD").unwrap();
    let mut second = read_at(&mut file, root + 32, 32);
    let (mut source, entry) = extraction_source(b"payload");

    // FIRST occupies clusters 3 and 4, SECOND originally occupies 5 and 6.
    for (cluster, bytes) in [(4u16, 1u32), (5, 1), (5, 1025), (5, 0), (0, 1)] {
        second[26..28].copy_from_slice(&cluster.to_le_bytes());
        second[28..32].copy_from_slice(&bytes.to_le_bytes());
        file.seek(SeekFrom::Start(root + 32)).unwrap();
        file.write_all(&second).unwrap();
        let original = read_at(&mut file, 0, size as usize);

        let result = extract_iso_file_to_fat32(&mut source, &entry, &file, SECTOR, capacity, "NEW");
        assert_eq!(file.metadata().unwrap().len(), size);
        assert!(read_at(&mut file, 0, original.len()) == original);
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidInput);
    }
}

#[test]
fn extraction_does_not_publish_truncated_iso_file() {
    use flintusk_image::{extract_iso_file_to_fat32, format_fat32};
    use std::io::Seek;

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let (mut source, entry) = extraction_source(&vec![0x42; 65_537]);
    source
        .set_len(entry.offset_bytes + entry.size_bytes - 1)
        .unwrap();
    assert!(
        extract_iso_file_to_fat32(&mut source, &entry, &file, SECTOR, capacity, "BROKEN").is_err()
    );
    assert_eq!(source.stream_position().unwrap(), 123);
    assert_eq!(read_at(&mut file, root, 512), vec![0; 512]);
    assert_eq!(
        read_at(&mut file, root + SECTOR, 65_537),
        vec![0xa5; 65_537]
    );
    assert_extraction_bounds(&mut file, capacity);
}

#[test]
fn creates_fat32_root_subdirectories() {
    use flintusk_image::{create_fat32_root_directory, format_fat32};

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let mut parent = vec![0; 512];
    for (slot, (name, short)) in [("EFI", b"EFI        "), ("BOOT.DIR", b"BOOT    DIR")]
        .into_iter()
        .enumerate()
    {
        let cluster = slot as u32 + 3;
        create_fat32_root_directory(&file, SECTOR, capacity, name).unwrap();
        let record = &mut parent[slot * 32..(slot + 1) * 32];
        record[..11].copy_from_slice(short);
        record[11] = 0x10;
        record[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        assert_eq!(read_at(&mut file, root, 512), parent);
        let mut child = vec![0; 512];
        child[..11].copy_from_slice(b".          ");
        child[11] = 0x10;
        child[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        child[32..43].copy_from_slice(b"..         ");
        child[43] = 0x10;
        let data = root + u64::from(cluster - 2) * SECTOR;
        assert_eq!(read_at(&mut file, data, 512), child);
        assert_eq!(read_at(&mut file, data + SECTOR, 512), vec![0xa5; 512]);
        for fat in [32, 32 + u64::from(layout.sectors_per_fat)] {
            assert_eq!(
                read_at(&mut file, SECTOR + fat * SECTOR + u64::from(cluster) * 4, 8),
                [0xff, 0xff, 0xff, 0x0f, 0, 0, 0, 0]
            );
        }
        for sector in [1, 7] {
            let info = read_at(&mut file, SECTOR + sector * SECTOR + 488, 8);
            assert_eq!(
                &info[..4],
                &(layout.cluster_count + 1 - cluster).to_le_bytes()
            );
            assert_eq!(&info[4..], &(cluster + 1).to_le_bytes());
        }
        assert_extraction_bounds(&mut file, capacity);
    }
}

#[test]
fn root_subdirectory_rejections_leave_image_unchanged() {
    use flintusk_image::{
        allocate_fat32, create_fat32_root_directory, create_fat32_root_entry, format_fat32,
    };

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    create_fat32_root_directory(&file, SECTOR, capacity, "EFI").unwrap();
    create_fat32_root_entry(&file, SECTOR, capacity, "FILE", None, 0).unwrap();
    let original = read_at(&mut file, 0, size as usize);
    for (name, kind) in [
        ("EFI", ErrorKind::AlreadyExists),
        ("FILE", ErrorKind::AlreadyExists),
        (".", ErrorKind::InvalidInput),
        ("..", ErrorKind::InvalidInput),
        ("bad", ErrorKind::InvalidInput),
        ("A/B", ErrorKind::InvalidInput),
        ("TOOLONGXX", ErrorKind::InvalidInput),
        ("", ErrorKind::InvalidInput),
    ] {
        assert_eq!(
            create_fat32_root_directory(&file, SECTOR, capacity, name)
                .unwrap_err()
                .kind(),
            kind
        );
        assert!(read_at(&mut file, 0, original.len()) == original);
    }
    for i in 0..14 {
        create_fat32_root_entry(&file, SECTOR, capacity, &format!("F{i}"), None, 0).unwrap();
    }
    let original = read_at(&mut file, 0, size as usize);
    assert_eq!(
        create_fat32_root_directory(&file, SECTOR, capacity, "FULL")
            .unwrap_err()
            .kind(),
        ErrorKind::StorageFull
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
    format_fat32(&mut file, SECTOR, capacity).unwrap();
    allocate_fat32(
        &file,
        SECTOR,
        capacity,
        u64::from(layout.cluster_count - 1) * SECTOR,
    )
    .unwrap();
    let original = read_at(&mut file, 0, size as usize);
    assert_eq!(
        create_fat32_root_directory(&file, SECTOR, capacity, "FULL")
            .unwrap_err()
            .kind(),
        ErrorKind::StorageFull
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
    assert_extraction_bounds(&mut file, capacity);
}

#[test]
fn creates_nested_fat32_directories() {
    use flintusk_image::{create_fat32_directory, format_fat32};

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
    assert_eq!((efi, boot), (3, 4));

    let entry = |name: &[u8; 11], cluster: u32| {
        let mut entry = [0; 32];
        entry[..11].copy_from_slice(name);
        entry[11] = 0x10;
        entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        entry
    };
    let mut expected = vec![0; 512];
    expected[..32].copy_from_slice(&entry(b"EFI        ", efi));
    assert_eq!(read_at(&mut file, root, 512), expected);
    expected[..32].copy_from_slice(&entry(b".          ", efi));
    expected[32..64].copy_from_slice(&entry(b"..         ", 0));
    expected[64..96].copy_from_slice(&entry(b"BOOT       ", boot));
    assert_eq!(read_at(&mut file, root + SECTOR, 512), expected);
    expected[..32].copy_from_slice(&entry(b".          ", boot));
    expected[32..64].copy_from_slice(&entry(b"..         ", efi));
    expected[64..96].fill(0);
    assert_eq!(read_at(&mut file, root + 2 * SECTOR, 512), expected);
    assert_eq!(read_at(&mut file, root + 3 * SECTOR, 512), vec![0xa5; 512]);
    for fat in [32, 32 + u64::from(layout.sectors_per_fat)] {
        assert_eq!(
            read_at(&mut file, SECTOR + fat * SECTOR + 8, 16),
            [
                0xff, 0xff, 0xff, 0x0f, 0xff, 0xff, 0xff, 0x0f, 0xff, 0xff, 0xff, 0x0f, 0, 0, 0, 0
            ]
        );
    }
    for sector in [1, 7] {
        let info = read_at(&mut file, SECTOR + sector * SECTOR + 488, 8);
        assert_eq!(&info[..4], &(layout.cluster_count - 3).to_le_bytes());
        assert_eq!(&info[4..], &5u32.to_le_bytes());
    }
    assert_extraction_bounds(&mut file, capacity);
}

#[test]
fn nested_directory_rejections_preserve_image() {
    use flintusk_image::{
        allocate_fat32, create_fat32_directory, create_fat32_root_entry, format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
    assert_eq!(
        create_fat32_directory(&file, SECTOR, capacity, boot, "X64").unwrap(),
        5
    );
    let data = allocate_fat32(&file, SECTOR, capacity, 512)
        .unwrap()
        .unwrap();
    create_fat32_root_entry(&file, SECTOR, capacity, "FILE", Some(data), 512).unwrap();
    // A regular file may contain bytes indistinguishable from directory dot entries.
    let mut fake = read_at(&mut file, root + SECTOR, 512);
    fake[26..28].copy_from_slice(&(data.first_cluster as u16).to_le_bytes());
    file.seek(SeekFrom::Start(data.data_offset)).unwrap();
    file.write_all(&fake).unwrap();
    let original = read_at(&mut file, 0, size as usize);
    for parent in [
        0,
        1,
        data.first_cluster,
        data.first_cluster + 1,
        layout.cluster_count + 2,
        u32::MAX,
    ] {
        assert!(create_fat32_directory(&file, SECTOR, capacity, parent, "NEW").is_err());
        assert!(read_at(&mut file, 0, original.len()) == original);
    }
    assert_eq!(
        create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT")
            .unwrap_err()
            .kind(),
        ErrorKind::AlreadyExists
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
    for position in [
        SECTOR + (32 + u64::from(layout.sectors_per_fat)) * SECTOR + u64::from(efi) * 4,
        root + SECTOR + 32 + 26,
        root + 11,
    ] {
        let previous = read_at(&mut file, position, 1);
        file.seek(SeekFrom::Start(position)).unwrap();
        file.write_all(&[1]).unwrap();
        let corrupt = read_at(&mut file, 0, size as usize);
        assert!(create_fat32_directory(&file, SECTOR, capacity, boot, "NEW").is_err());
        assert!(read_at(&mut file, 0, corrupt.len()) == corrupt);
        file.seek(SeekFrom::Start(position)).unwrap();
        file.write_all(&previous).unwrap();
    }
    for i in 0..13 {
        create_fat32_directory(&file, SECTOR, capacity, efi, &format!("D{i}")).unwrap();
    }
    let original = read_at(&mut file, 0, size as usize);
    assert_eq!(
        create_fat32_directory(&file, SECTOR, capacity, efi, "FULL")
            .unwrap_err()
            .kind(),
        ErrorKind::StorageFull
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
    assert_extraction_bounds(&mut file, capacity);
}

#[test]
fn cross_linked_parent_first_fat() {
    assert_cross_linked_directory_rejected(true, 1, false);
}

#[test]
fn cross_linked_parent_second_fat() {
    assert_cross_linked_directory_rejected(true, 2, false);
}

#[test]
fn cross_linked_parent_both_fats() {
    assert_cross_linked_directory_rejected(true, 3, false);
}

#[test]
fn cross_linked_ancestor_first_fat() {
    assert_cross_linked_directory_rejected(false, 1, false);
}

#[test]
fn cross_linked_ancestor_second_fat() {
    assert_cross_linked_directory_rejected(false, 2, false);
}

#[test]
fn cross_linked_ancestor_both_fats() {
    assert_cross_linked_directory_rejected(false, 3, false);
}

#[test]
fn free_cluster_link_to_parent_first_fat() {
    assert_cross_linked_directory_rejected(true, 1, true);
}

#[test]
fn free_cluster_link_to_parent_second_fat() {
    assert_cross_linked_directory_rejected(true, 2, true);
}

#[test]
fn free_cluster_link_to_parent_both_fats() {
    assert_cross_linked_directory_rejected(true, 3, true);
}

#[test]
fn free_cluster_link_to_ancestor_first_fat() {
    assert_cross_linked_directory_rejected(false, 1, true);
}

#[test]
fn free_cluster_link_to_ancestor_second_fat() {
    assert_cross_linked_directory_rejected(false, 2, true);
}

#[test]
fn free_cluster_link_to_ancestor_both_fats() {
    assert_cross_linked_directory_rejected(false, 3, true);
}

fn assert_cross_linked_directory_rejected(target_is_parent: bool, copies: u8, later_free: bool) {
    use flintusk_image::{
        allocate_fat32, create_fat32_directory, create_fat32_root_entry, format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let data = allocate_fat32(&file, SECTOR, capacity, 2 * SECTOR)
        .unwrap()
        .unwrap();
    create_fat32_root_entry(&file, SECTOR, capacity, "FILE", Some(data), 2 * SECTOR).unwrap();
    let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
    let target = if target_is_parent { boot } else { efi };
    let source = if later_free {
        layout.cluster_count + 1
    } else {
        data.first_cluster + 1
    };
    assert!(!later_free || source > boot + 1);
    for copy in 0..2 {
        if copies & (1 << copy) != 0 {
            let fat = SECTOR + (32 + copy * u64::from(layout.sectors_per_fat)) * SECTOR;
            file.seek(SeekFrom::Start(fat + u64::from(source) * 4))
                .unwrap();
            file.write_all(&target.to_le_bytes()).unwrap();
        }
    }
    let original = read_at(&mut file, 0, size as usize);
    assert!(
        create_fat32_directory(&file, SECTOR, capacity, boot, "NEW").is_err(),
        "accepted incoming link from cluster {source} to {target} in FAT copies {copies}"
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
}

#[test]
fn duplicate_parent_directory_reference() {
    assert_ancestor_alias_rejected(true, 0x10);
}

#[test]
fn duplicate_ancestor_directory_reference() {
    assert_ancestor_alias_rejected(false, 0x10);
}

#[test]
fn regular_file_alias_to_parent() {
    assert_ancestor_alias_rejected(true, 0x20);
}

#[test]
fn regular_file_alias_to_ancestor() {
    assert_ancestor_alias_rejected(false, 0x20);
}

fn assert_ancestor_alias_rejected(target_is_parent: bool, attributes: u8) {
    use flintusk_image::{create_fat32_directory, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
    let position = if target_is_parent {
        root + SECTOR + 64
    } else {
        root
    };
    let mut alias = read_at(&mut file, position, 32);
    alias[..11].copy_from_slice(b"ALIAS      ");
    alias[11] = attributes;
    if attributes == 0x20 {
        alias[28..32].copy_from_slice(&512u32.to_le_bytes());
    }
    file.seek(SeekFrom::Start(position + 32)).unwrap();
    file.write_all(&alias).unwrap();
    let original = read_at(&mut file, 0, size as usize);
    assert_eq!(
        create_fat32_directory(&file, SECTOR, capacity, boot, "NEW")
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
}

#[test]
fn unrelated_chain_disagreement_first_fat() {
    assert_unrelated_chain_disagreement_rejected(0);
}

#[test]
fn unrelated_chain_disagreement_second_fat() {
    assert_unrelated_chain_disagreement_rejected(1);
}

fn assert_unrelated_chain_disagreement_rejected(copy: u64) {
    use flintusk_image::{
        allocate_fat32, create_fat32_directory, create_fat32_root_entry, format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let data = allocate_fat32(&file, SECTOR, capacity, 2 * SECTOR)
        .unwrap()
        .unwrap();
    create_fat32_root_entry(&file, SECTOR, capacity, "FILE", Some(data), 2 * SECTOR).unwrap();
    let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
    // Both copies still describe contiguous chains, but one splits the file.
    let fat = SECTOR + (32 + copy * u64::from(layout.sectors_per_fat)) * SECTOR;
    file.seek(SeekFrom::Start(fat + u64::from(data.first_cluster) * 4))
        .unwrap();
    file.write_all(&0x0fff_ffffu32.to_le_bytes()).unwrap();
    let original = read_at(&mut file, 0, size as usize);
    assert_eq!(
        create_fat32_directory(&file, SECTOR, capacity, boot, "NEW")
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
}

#[test]
fn sibling_directory_alias_preserves_image() {
    assert_sibling_reference_rejected(false, 0x10);
}

#[test]
fn sibling_file_alias_preserves_image() {
    assert_sibling_reference_rejected(false, 0x20);
}

#[test]
fn sibling_directory_referencing_next_free_cluster_preserves_image() {
    assert_sibling_reference_rejected(true, 0x10);
}

#[test]
fn sibling_file_referencing_next_free_cluster_preserves_image() {
    assert_sibling_reference_rejected(true, 0x20);
}

fn assert_sibling_reference_rejected(next_free: bool, attributes: u8) {
    use flintusk_image::{create_fat32_directory, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let sibling = create_fat32_directory(&file, SECTOR, capacity, 2, "OTHER").unwrap();
    let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();

    let mut entry = [0; 32];
    entry[..11].copy_from_slice(b"ALIAS      ");
    entry[11] = attributes;
    let cluster = if next_free { boot + 1 } else { boot };
    entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    if attributes == 0x20 {
        entry[28..32].copy_from_slice(&512u32.to_le_bytes());
    }
    file.seek(SeekFrom::Start(root + u64::from(sibling - 2) * SECTOR + 64))
        .unwrap();
    file.write_all(&entry).unwrap();
    let original = read_at(&mut file, 0, size as usize);
    assert_eq!(
        create_fat32_directory(&file, SECTOR, capacity, boot, "NEW")
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
}

#[test]
fn creates_nested_fat32_file_entries() {
    use flintusk_image::{
        allocate_fat32, create_fat32_directory, create_fat32_entry, format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
    let chain = allocate_fat32(&file, SECTOR, capacity, 513)
        .unwrap()
        .unwrap();
    assert_eq!((chain.first_cluster, chain.cluster_count), (5, 2));
    file.seek(SeekFrom::Start(chain.data_offset)).unwrap();
    file.write_all(&[0x42; 513]).unwrap();
    let mut expected = read_at(&mut file, 0, size as usize);
    create_fat32_entry(
        &file,
        SECTOR,
        capacity,
        boot,
        "BOOTX64.EFI",
        Some(chain),
        513,
    )
    .unwrap();
    create_fat32_entry(&file, SECTOR, capacity, boot, "EMPTY", None, 0).unwrap();
    let slot = (root + 2 * SECTOR + 64) as usize;
    let mut entry = [0; 32];
    entry[..11].copy_from_slice(b"BOOTX64 EFI");
    entry[11] = 0x20;
    entry[26..28].copy_from_slice(&5u16.to_le_bytes());
    entry[28..32].copy_from_slice(&513u32.to_le_bytes());
    expected[slot..slot + 32].copy_from_slice(&entry);
    entry[..11].copy_from_slice(b"EMPTY      ");
    entry[26..32].fill(0);
    expected[slot + 32..slot + 64].copy_from_slice(&entry);
    assert!(read_at(&mut file, 0, size as usize) == expected);
    assert_eq!(file.metadata().unwrap().len(), size);
}

#[test]
fn nested_file_rejections_preserve_image() {
    use flintusk_image::{
        allocate_fat32, create_fat32_directory, create_fat32_entry, create_fat32_root_entry,
        format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
    let chain = allocate_fat32(&file, SECTOR, capacity, 512)
        .unwrap()
        .unwrap();
    create_fat32_root_entry(&file, SECTOR, capacity, "FILE", Some(chain), 512).unwrap();
    let unused = allocate_fat32(&file, SECTOR, capacity, 513)
        .unwrap()
        .unwrap();
    // Even convincing dot records cannot turn a regular file into a directory.
    let mut fake = read_at(&mut file, root + 2 * SECTOR, 64);
    fake[26..28].copy_from_slice(&(chain.first_cluster as u16).to_le_bytes());
    file.seek(SeekFrom::Start(chain.data_offset)).unwrap();
    file.write_all(&fake).unwrap();
    create_fat32_entry(&file, SECTOR, capacity, boot, "EMPTY", None, 0).unwrap();
    let original = read_at(&mut file, 0, size as usize);
    assert_eq!(
        create_fat32_entry(&file, SECTOR, capacity, efi, "BOOT", None, 0)
            .unwrap_err()
            .kind(),
        ErrorKind::AlreadyExists
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
    for parent in [
        0,
        1,
        chain.first_cluster,
        unused.first_cluster + 1,
        unused.first_cluster,
        unused.first_cluster + 2,
        layout.cluster_count + 2,
        u32::MAX,
    ] {
        assert_eq!(
            create_fat32_entry(&file, SECTOR, capacity, parent, "NEW", None, 0)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert!(read_at(&mut file, 0, original.len()) == original);
    }
    assert_eq!(
        create_fat32_entry(&file, SECTOR, capacity, boot, "EMPTY", Some(unused), 513)
            .unwrap_err()
            .kind(),
        ErrorKind::AlreadyExists
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
    assert_eq!(
        create_fat32_entry(&file, SECTOR, capacity, boot, "ALIAS", Some(chain), 512)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert!(read_at(&mut file, 0, original.len()) == original);

    for i in 0..13 {
        create_fat32_entry(&file, SECTOR, capacity, boot, &format!("F{i}"), None, 0).unwrap();
    }
    let original = read_at(&mut file, 0, size as usize);
    assert_eq!(
        create_fat32_entry(&file, SECTOR, capacity, boot, "FULL", Some(unused), 513)
            .unwrap_err()
            .kind(),
        ErrorKind::StorageFull
    );
    assert!(read_at(&mut file, 0, original.len()) == original);
    assert_eq!(file.metadata().unwrap().len(), size);
}

#[test]
fn nested_file_rejects_cross_linked_allocations() {
    use flintusk_image::{
        allocate_fat32, create_fat32_directory, create_fat32_entry, format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let size = capacity + 2 * SECTOR;
    let mut file = fixture(size);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
    let chain = allocate_fat32(&file, SECTOR, capacity, 513)
        .unwrap()
        .unwrap();
    // A live regular file points into the middle of the proposed allocation.
    let mut alias = [0; 32];
    alias[..11].copy_from_slice(b"ALIAS      ");
    alias[11] = 0x20;
    alias[26..28].copy_from_slice(&((chain.first_cluster + 1) as u16).to_le_bytes());
    alias[28..32].copy_from_slice(&1u32.to_le_bytes());
    file.seek(SeekFrom::Start(root + 32)).unwrap();
    file.write_all(&alias).unwrap();
    let corrupt = read_at(&mut file, 0, size as usize);
    assert_eq!(
        create_fat32_entry(&file, SECTOR, capacity, boot, "NEW", Some(chain), 513)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    assert!(read_at(&mut file, 0, corrupt.len()) == corrupt);
    file.seek(SeekFrom::Start(root + 32)).unwrap();
    file.write_all(&[0; 32]).unwrap();
    for copy in 0..2 {
        let fat = SECTOR + (32 + copy * u64::from(layout.sectors_per_fat)) * SECTOR;
        let position = fat + u64::from(layout.cluster_count + 1) * 4;
        for target in [boot, chain.first_cluster] {
            file.seek(SeekFrom::Start(position)).unwrap();
            file.write_all(&target.to_le_bytes()).unwrap();
            let corrupt = read_at(&mut file, 0, size as usize);
            assert_eq!(
                create_fat32_entry(&file, SECTOR, capacity, boot, "NEW", Some(chain), 513)
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidInput
            );
            assert!(read_at(&mut file, 0, corrupt.len()) == corrupt);
        }
        file.seek(SeekFrom::Start(position)).unwrap();
        file.write_all(&[0; 4]).unwrap();
    }
    assert_eq!(file.metadata().unwrap().len(), size);
}

#[test]
fn extracts_iso_file_into_nested_fat32_directory() {
    use flintusk_image::{
        allocate_fat32, create_fat32_directory, extract_iso_file_to_fat32_directory, find_uefi_x64,
        format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    let payload: Vec<u8> = (0..513).map(|i| (i % 251) as u8).collect();
    let iso = uefi_iso_fixture(&payload);
    let mut source = tempfile::tempfile().unwrap();
    source.write_all(&iso).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();
    let entry = find_uefi_x64(&mut source).unwrap().unwrap();

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
    let ancestors = read_at(&mut file, root, 1024);
    let mut expected_boot = read_at(&mut file, root + 2 * SECTOR, 512);
    extract_iso_file_to_fat32_directory(
        &mut source,
        &entry,
        &file,
        SECTOR,
        capacity,
        boot,
        "BOOTX64.EFI",
    )
    .unwrap();
    assert_eq!(source.stream_position().unwrap(), 123);
    let record = &mut expected_boot[64..96];
    record[..11].copy_from_slice(b"BOOTX64 EFI");
    record[11] = 0x20;
    record[26..28].copy_from_slice(&5u16.to_le_bytes());
    record[28..32].copy_from_slice(&513u32.to_le_bytes());
    assert_eq!(read_at(&mut file, root, 1024), ancestors);
    assert_eq!(read_at(&mut file, root + 2 * SECTOR, 512), expected_boot);
    assert_eq!(read_at(&mut file, root + 3 * SECTOR, 513), payload);
    assert_eq!(
        read_at(&mut file, root + 3 * SECTOR + 513, 511),
        vec![0; 511]
    );

    let orphan = allocate_fat32(&file, SECTOR, capacity, SECTOR)
        .unwrap()
        .unwrap();
    let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);
    for (parent, name, error) in [
        (boot, "BOOTX64.EFI", ErrorKind::AlreadyExists),
        (efi, "BOOT", ErrorKind::AlreadyExists),
        (orphan.first_cluster, "NEW", ErrorKind::InvalidInput),
        (5, "NEW", ErrorKind::InvalidInput),
        (0, "NEW", ErrorKind::InvalidInput),
        (orphan.first_cluster + 1, "NEW", ErrorKind::InvalidInput),
    ] {
        assert_eq!(
            extract_iso_file_to_fat32_directory(
                &mut source,
                &entry,
                &file,
                SECTOR,
                capacity,
                parent,
                name,
            )
            .unwrap_err()
            .kind(),
            error
        );
        assert!(read_at(&mut file, 0, original.len()) == original);
        assert_extraction_bounds(&mut file, capacity);
    }
}

fn uefi_iso_fixture(payload: &[u8]) -> Vec<u8> {
    let mut data = vec![0; 2 * 2048];
    data.extend_from_slice(payload);
    let (mut iso, _) = iso_fixture(&data);
    for (block, name, extent, size, flags) in [
        (18, b"EFI".as_slice(), 19u32, 2048u32, 2),
        (19, b"BOOT".as_slice(), 20, 2048, 2),
        (20, b"BOOTX64.EFI;1".as_slice(), 21, payload.len() as u32, 0),
    ] {
        let length = 33 + name.len() + usize::from(name.len().is_multiple_of(2));
        let record = &mut iso[block * 2048..block * 2048 + length];
        record[0] = length as u8;
        record[2..6].copy_from_slice(&extent.to_le_bytes());
        record[6..10].copy_from_slice(&extent.to_be_bytes());
        record[10..14].copy_from_slice(&size.to_le_bytes());
        record[14..18].copy_from_slice(&size.to_be_bytes());
        record[25] = flags;
        record[28..32].copy_from_slice(&[1, 0, 0, 1]);
        record[32] = name.len() as u8;
        record[33..33 + name.len()].copy_from_slice(name);
    }
    iso
}

#[test]
fn extracts_uefi_x64_loader_into_fresh_fat32() {
    use flintusk_image::{extract_uefi_x64_to_fat32, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let payload: Vec<u8> = (0..513).map(|i| (i % 251) as u8).collect();
    let mut source = tempfile::tempfile().unwrap();
    source.write_all(&uefi_iso_fixture(&payload)).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();
    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;

    extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity).unwrap();

    assert_eq!(source.stream_position().unwrap(), 123);
    for (position, name, attributes, cluster, size) in [
        (root, b"EFI        ", 0x10, 3u16, 0u32),
        (root + SECTOR + 64, b"BOOT       ", 0x10, 4, 0),
        (root + 2 * SECTOR + 64, b"BOOTX64 EFI", 0x20, 5, 513),
    ] {
        let mut expected = [0; 32];
        expected[..11].copy_from_slice(name);
        expected[11] = attributes;
        expected[26..28].copy_from_slice(&cluster.to_le_bytes());
        expected[28..32].copy_from_slice(&size.to_le_bytes());
        assert_eq!(read_at(&mut file, position, 32), expected);
        assert_eq!(read_at(&mut file, position + 32, 32), [0; 32]);
    }
    assert_eq!(
        read_at(&mut file, root + 3 * SECTOR, payload.len()),
        payload
    );
    assert_eq!(read_at(&mut file, root + 3 * SECTOR + 513, 511), [0; 511]);
    assert_extraction_bounds(&mut file, capacity);
}

#[test]
fn rejects_repeated_uefi_x64_extraction_without_writes() {
    use flintusk_image::{extract_uefi_x64_to_fat32, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let payload: Vec<u8> = (0..513).map(|i| (i % 251) as u8).collect();
    let mut source = tempfile::tempfile().unwrap();
    source.write_all(&uefi_iso_fixture(&payload)).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity).unwrap();
    assert_eq!(source.stream_position().unwrap(), 123);
    assert_eq!(
        read_at(&mut file, root + 3 * SECTOR, payload.len()),
        payload
    );
    assert_extraction_bounds(&mut file, capacity);
    let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);

    source.seek(SeekFrom::Start(456)).unwrap();
    assert_eq!(
        extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity)
            .unwrap_err()
            .kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(source.stream_position().unwrap(), 456);
    assert!(read_at(&mut file, 0, original.len()) == original);
    assert_extraction_bounds(&mut file, capacity);
}

#[test]
fn extracts_uefi_x64_loader_with_exact_cluster_capacity() {
    assert_exact_uefi_x64_capacity(513, 4);
}

#[test]
fn extracts_single_cluster_uefi_x64_loader_with_exact_cluster_capacity() {
    assert_exact_uefi_x64_capacity(512, 3);
}

fn assert_exact_uefi_x64_capacity(payload_len: usize, free_clusters: u32) {
    use flintusk_image::{allocate_fat32, extract_uefi_x64_to_fat32, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let payload: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();
    let mut source = tempfile::tempfile().unwrap();
    source.write_all(&uefi_iso_fixture(&payload)).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    assert_eq!(layout.sectors_per_cluster, 1);
    allocate_fat32(
        &file,
        SECTOR,
        capacity,
        u64::from(layout.cluster_count - free_clusters - 1) * SECTOR,
    )
    .unwrap();

    let efi = layout.cluster_count + 2 - free_clusters;
    let boot = efi + 1;
    let loader = boot + 1;
    let fat_size = u64::from(layout.sectors_per_fat) * SECTOR;
    let fat_start = SECTOR + u64::from(layout.reserved_sectors) * SECTOR;
    let fat_len = ((layout.cluster_count + 2) * 4) as usize;
    let mut expected_fat = read_at(&mut file, fat_start, fat_len);
    assert_eq!(
        read_at(&mut file, fat_start + fat_size, fat_len),
        expected_fat
    );
    assert!(
        expected_fat[8..efi as usize * 4]
            .chunks_exact(4)
            .all(|entry| entry != [0; 4])
    );
    assert_eq!(
        &expected_fat[efi as usize * 4..],
        &vec![0; free_clusters as usize * 4]
    );
    for sector in [1, 7] {
        assert_eq!(
            read_at(&mut file, SECTOR + sector * SECTOR + 488, 4),
            free_clusters.to_le_bytes()
        );
    }

    extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity).unwrap();

    assert_eq!(source.stream_position().unwrap(), 123);
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
    let data = |cluster: u32| root + u64::from(cluster - 2) * SECTOR;
    let entry = |name: &[u8; 11], attributes: u8, cluster: u32, size: u32| {
        let mut entry = [0; 32];
        entry[..11].copy_from_slice(name);
        entry[11] = attributes;
        entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        entry[28..32].copy_from_slice(&size.to_le_bytes());
        entry
    };
    let mut directory = [0; 512];
    directory[..32].copy_from_slice(&entry(b"EFI        ", 0x10, efi, 0));
    assert_eq!(read_at(&mut file, root, 512), directory);
    directory[..32].copy_from_slice(&entry(b".          ", 0x10, efi, 0));
    directory[32..64].copy_from_slice(&entry(b"..         ", 0x10, 0, 0));
    directory[64..96].copy_from_slice(&entry(b"BOOT       ", 0x10, boot, 0));
    assert_eq!(read_at(&mut file, data(efi), 512), directory);
    directory[..32].copy_from_slice(&entry(b".          ", 0x10, boot, 0));
    directory[32..64].copy_from_slice(&entry(b"..         ", 0x10, efi, 0));
    directory[64..96].copy_from_slice(&entry(b"BOOTX64 EFI", 0x20, loader, payload_len as u32));
    assert_eq!(read_at(&mut file, data(boot), 512), directory);
    assert_eq!(read_at(&mut file, data(loader), payload.len()), payload);
    let slack = (free_clusters - 2) as usize * SECTOR as usize - payload_len;
    assert_eq!(
        read_at(&mut file, data(loader) + payload_len as u64, slack),
        vec![0; slack]
    );

    let last_cluster = layout.cluster_count + 1;
    for cluster in efi..=last_cluster {
        let link = if cluster >= loader && cluster < last_cluster {
            cluster + 1
        } else {
            0x0fff_ffff
        };
        let offset = cluster as usize * 4;
        expected_fat[offset..offset + 4].copy_from_slice(&link.to_le_bytes());
    }
    for fat in [fat_start, fat_start + fat_size] {
        assert_eq!(read_at(&mut file, fat, fat_len), expected_fat);
    }
    for sector in [1, 7] {
        let info = read_at(&mut file, SECTOR + sector * SECTOR + 488, 8);
        assert_eq!(&info[..4], &0u32.to_le_bytes());
        assert_eq!(&info[4..], &u32::MAX.to_le_bytes());
    }
    assert_extraction_bounds(&mut file, capacity);
}

#[test]
fn rejects_uefi_x64_extraction_with_insufficient_clusters_without_writes() {
    // Leave three clusters free: two for directories and one for the loader.
    assert_insufficient_uefi_x64_capacity(513, 3, false);
}

#[test]
fn rejects_single_cluster_uefi_x64_extraction_with_insufficient_clusters_without_writes() {
    assert_insufficient_uefi_x64_capacity(512, 2, false);
}

#[test]
fn rejects_uefi_x64_extraction_with_existing_efi_and_one_free_cluster() {
    assert_insufficient_uefi_x64_capacity(512, 1, true);
}

fn assert_insufficient_uefi_x64_capacity(payload_len: usize, free_clusters: u32, efi_exists: bool) {
    use flintusk_image::{
        allocate_fat32, create_fat32_directory, extract_uefi_x64_to_fat32, format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    let mut source = tempfile::tempfile().unwrap();
    source
        .write_all(&uefi_iso_fixture(&vec![0x42; payload_len]))
        .unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    assert_eq!(layout.sectors_per_cluster, 1);
    if efi_exists {
        create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
    }
    allocate_fat32(
        &file,
        SECTOR,
        capacity,
        u64::from(layout.cluster_count - free_clusters - 1 - u32::from(efi_exists)) * SECTOR,
    )
    .unwrap();
    let fat_start = SECTOR + u64::from(layout.reserved_sectors) * SECTOR;
    let fat = read_at(
        &mut file,
        fat_start,
        ((layout.cluster_count + 2) * 4) as usize,
    );
    assert_eq!(
        fat[8..]
            .chunks_exact(4)
            .filter(|entry| *entry == [0; 4])
            .count(),
        free_clusters as usize
    );
    let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);

    assert_eq!(
        extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity)
            .unwrap_err()
            .kind(),
        ErrorKind::StorageFull
    );
    assert_eq!(source.stream_position().unwrap(), 123);
    assert_extraction_bounds(&mut file, capacity);
    assert!(read_at(&mut file, 0, original.len()) == original);
}

#[test]
fn rejects_missing_or_malformed_uefi_x64_paths_without_writes() {
    use flintusk_image::{extract_uefi_x64_to_fat32, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    format_fat32(&mut file, SECTOR, capacity).unwrap();
    let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);
    for (block, field, value, error) in [
        (18, 33, b'X', ErrorKind::NotFound),
        (19, 33, b'X', ErrorKind::NotFound),
        (20, 33, b'X', ErrorKind::NotFound),
        (18, 25, 0, ErrorKind::InvalidData),
        (19, 25, 0, ErrorKind::InvalidData),
        (20, 25, 2, ErrorKind::InvalidData),
        (20, 6, 1, ErrorKind::InvalidData),
    ] {
        let mut iso = uefi_iso_fixture(b"loader");
        iso[block * 2048 + field] = value;
        let mut source = tempfile::tempfile().unwrap();
        source.write_all(&iso).unwrap();
        source.seek(SeekFrom::Start(123)).unwrap();
        assert_eq!(
            extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity)
                .unwrap_err()
                .kind(),
            error
        );
        assert_eq!(source.stream_position().unwrap(), 123);
        assert!(read_at(&mut file, 0, original.len()) == original);
        assert_extraction_bounds(&mut file, capacity);
    }
}

#[test]
fn rejects_ambiguous_uefi_x64_paths_without_writes() {
    use flintusk_image::{extract_uefi_x64_to_fat32, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    format_fat32(&mut file, SECTOR, capacity).unwrap();
    let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);
    for (block, name) in [
        (18, b"EFI".as_slice()),
        (19, b"BOOT".as_slice()),
        (20, b"BOOTX64.EFI".as_slice()),
        (20, b"BOOTX64.EFI;1".as_slice()),
    ] {
        let mut iso = uefi_iso_fixture(b"loader");
        let start = block * 2048;
        let offset = start + usize::from(iso[start]);
        let length = 33 + name.len() + usize::from(name.len().is_multiple_of(2));
        iso.copy_within(start..start + 33, offset);
        iso[offset] = length as u8;
        iso[offset + 32] = name.len() as u8;
        iso[offset + 33..offset + 33 + name.len()].copy_from_slice(name);
        let mut source = tempfile::tempfile().unwrap();
        source.write_all(&iso).unwrap();
        source.seek(SeekFrom::Start(123)).unwrap();
        assert_eq!(
            extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData,
            "ambiguous path at block {block}"
        );
        assert_eq!(source.stream_position().unwrap(), 123);
        assert!(read_at(&mut file, 0, original.len()) == original);
        assert_extraction_bounds(&mut file, capacity);
    }
}

#[test]
fn rejects_empty_uefi_x64_loader_without_writes() {
    use flintusk_image::{extract_uefi_x64_to_fat32, find_uefi_x64, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let mut source = tempfile::tempfile().unwrap();
    source.write_all(&uefi_iso_fixture(&[])).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();
    assert_eq!(find_uefi_x64(&mut source).unwrap().unwrap().size_bytes, 0);
    assert_eq!(source.stream_position().unwrap(), 123);

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    format_fat32(&mut file, SECTOR, capacity).unwrap();
    let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);

    assert_eq!(
        extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(source.stream_position().unwrap(), 123);
    assert!(read_at(&mut file, 0, original.len()) == original);
    assert_extraction_bounds(&mut file, capacity);
}

#[test]
fn propagates_uefi_x64_loader_read_failure() {
    use flintusk_image::{extract_uefi_x64_to_fat32, find_uefi_x64, format_fat32};
    use std::io::{self, Read, Seek, SeekFrom, Write};

    struct FailingSource {
        file: std::fs::File,
        fail_at: u64,
    }

    impl Read for FailingSource {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let position = self.file.stream_position()?;
            if position >= self.fail_at {
                return Err(io::Error::other("injected loader read failure"));
            }
            let len = (self.fail_at - position).min(buffer.len() as u64) as usize;
            self.file.read(&mut buffer[..len])
        }
    }

    impl Seek for FailingSource {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.file.seek(position)
        }
    }

    let copied = 64 * 1024;
    let payload: Vec<u8> = (0..copied + 513).map(|i| (i % 251) as u8).collect();
    let mut source = FailingSource {
        file: tempfile::tempfile().unwrap(),
        fail_at: 21 * 2048 + copied as u64,
    };
    source.file.write_all(&uefi_iso_fixture(&payload)).unwrap();
    source.seek(SeekFrom::Start(123)).unwrap();
    let entry = find_uefi_x64(&mut source).unwrap().unwrap();
    assert_eq!(entry.offset_bytes + copied as u64, source.fail_at);
    assert_eq!(entry.size_bytes, payload.len() as u64);
    assert_eq!(source.stream_position().unwrap(), 123);

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
    let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;

    let error = extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity).unwrap_err();

    for (position, name, cluster) in [
        (root, b"EFI        ", 3u16),
        (root + SECTOR + 64, b"BOOT       ", 4),
        (root + 2 * SECTOR, b".          ", 4),
        (root + 2 * SECTOR + 32, b"..         ", 3),
    ] {
        let mut expected = [0; 32];
        expected[..11].copy_from_slice(name);
        expected[11] = 0x10;
        expected[26..28].copy_from_slice(&cluster.to_le_bytes());
        assert_eq!(read_at(&mut file, position, 32), expected);
    }
    assert_eq!(
        read_at(&mut file, root + 2 * SECTOR + 64, 1),
        [0],
        "BOOT directory must end before a loader entry becomes visible"
    );

    let fat_start = SECTOR + u64::from(layout.reserved_sectors) * SECTOR;
    let fat_size = u64::from(layout.sectors_per_fat) * SECTOR;
    let fat = read_at(&mut file, fat_start, fat_size as usize);
    assert_eq!(
        read_at(&mut file, fat_start + fat_size, fat_size as usize),
        fat
    );
    assert_eq!(&fat[..4], &0x0fff_fff8u32.to_le_bytes());
    for cluster in 1..=4 {
        assert_eq!(
            &fat[cluster * 4..cluster * 4 + 4],
            &0x0fff_ffffu32.to_le_bytes()
        );
    }
    assert!(
        fat[20..].iter().all(|&byte| byte == 0),
        "orphaned loader chain"
    );

    let info = read_at(&mut file, 2 * SECTOR, 512);
    assert_eq!(read_at(&mut file, 8 * SECTOR, 512), info);
    assert_eq!(&info[488..492], &(layout.cluster_count - 3).to_le_bytes());
    assert_eq!(&info[492..496], &5u32.to_le_bytes());

    assert_eq!(error.kind(), ErrorKind::Other);
    assert_eq!(error.to_string(), "injected loader read failure");
    assert_eq!(source.stream_position().unwrap(), 123);
    assert_extraction_bounds(&mut file, capacity);

    let replacement = vec![0x42; 123];
    let mut retry = tempfile::tempfile().unwrap();
    retry.write_all(&uefi_iso_fixture(&replacement)).unwrap();
    retry.seek(SeekFrom::Start(123)).unwrap();
    let ancestors = read_at(&mut file, root, 1024);
    let mut expected_boot = read_at(&mut file, root + 2 * SECTOR, 512);
    let data = root + 3 * SECTOR;
    assert_eq!(read_at(&mut file, data, copied), payload[..copied]);
    extract_uefi_x64_to_fat32(&mut retry, &file, SECTOR, capacity).unwrap();
    assert_eq!(retry.stream_position().unwrap(), 123);
    let record = &mut expected_boot[64..96];
    record[..11].copy_from_slice(b"BOOTX64 EFI");
    record[11] = 0x20;
    record[26..28].copy_from_slice(&5u16.to_le_bytes());
    record[28..32].copy_from_slice(&(replacement.len() as u32).to_le_bytes());
    assert_eq!(read_at(&mut file, root, 1024), ancestors);
    assert_eq!(read_at(&mut file, root + 2 * SECTOR, 512), expected_boot);
    assert_eq!(read_at(&mut file, data, replacement.len()), replacement);
    assert_eq!(
        read_at(
            &mut file,
            data + replacement.len() as u64,
            512 - replacement.len()
        ),
        vec![0; 512 - replacement.len()]
    );
    assert_eq!(read_at(&mut file, data + SECTOR, 512), payload[512..1024]);

    let mut expected_fat = fat;
    expected_fat[20..24].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
    for position in [fat_start, fat_start + fat_size] {
        assert_eq!(
            read_at(&mut file, position, fat_size as usize),
            expected_fat
        );
    }
    let mut expected_info = info;
    expected_info[488..492].copy_from_slice(&(layout.cluster_count - 4).to_le_bytes());
    expected_info[492..496].copy_from_slice(&6u32.to_le_bytes());
    for position in [2 * SECTOR, 8 * SECTOR] {
        assert_eq!(read_at(&mut file, position, 512), expected_info);
    }
    assert_extraction_bounds(&mut file, capacity);
}

#[test]
fn rejects_invalid_existing_uefi_directories_without_writes() {
    use flintusk_image::{create_fat32_directory, extract_uefi_x64_to_fat32, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    for (parent, name, replacement) in [
        (2, "OTHER", b"EFI        ".as_slice()),
        (3, "OTHER", b"BOOT       ".as_slice()),
        (4, "", b"BAD        ".as_slice()),
    ] {
        let mut file = fixture(capacity + 2 * SECTOR);
        let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
        let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
        let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
        let boot = create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
        let position = if parent == boot {
            root + 2 * SECTOR
        } else {
            create_fat32_directory(&file, SECTOR, capacity, parent, name).unwrap();
            if parent == 2 {
                root + 32
            } else {
                root + SECTOR + 96
            }
        };
        file.seek(SeekFrom::Start(position)).unwrap();
        file.write_all(replacement).unwrap();
        let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);

        let mut source = tempfile::tempfile().unwrap();
        source.write_all(&uefi_iso_fixture(b"loader")).unwrap();
        source.seek(SeekFrom::Start(123)).unwrap();
        assert!(extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity).is_err());
        assert_eq!(source.stream_position().unwrap(), 123);
        assert!(read_at(&mut file, 0, original.len()) == original);
        assert_extraction_bounds(&mut file, capacity);
    }
}

#[test]
fn extracts_uefi_loader_with_exact_remaining_capacity_and_existing_directories() {
    use flintusk_image::{
        allocate_fat32, create_fat32_directory, extract_uefi_x64_to_fat32, format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    for boot_exists in [false, true] {
        let capacity = MIN_SECTORS * SECTOR;
        let mut file = fixture(capacity + 2 * SECTOR);
        let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
        let efi = create_fat32_directory(&file, SECTOR, capacity, 2, "EFI").unwrap();
        if boot_exists {
            create_fat32_directory(&file, SECTOR, capacity, efi, "BOOT").unwrap();
        }
        allocate_fat32(
            &file,
            SECTOR,
            capacity,
            u64::from(layout.cluster_count - 4) * SECTOR,
        )
        .unwrap();
        let mut source = tempfile::tempfile().unwrap();
        source.write_all(&uefi_iso_fixture(b"loader")).unwrap();
        source.seek(SeekFrom::Start(123)).unwrap();
        extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity).unwrap();
        assert_eq!(source.stream_position().unwrap(), 123);
        assert_eq!(read_at(&mut file, capacity + SECTOR - 512, 6), b"loader");
        assert_eq!(read_at(&mut file, capacity + SECTOR - 506, 506), [0; 506]);
        for sector in [1, 7] {
            assert_eq!(
                read_at(&mut file, SECTOR + sector * SECTOR + 488, 8),
                [0, 0, 0, 0, 255, 255, 255, 255]
            );
        }
        let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);
        assert_eq!(
            extract_uefi_x64_to_fat32(&mut source, &file, SECTOR, capacity)
                .unwrap_err()
                .kind(),
            ErrorKind::AlreadyExists
        );
        assert!(read_at(&mut file, 0, original.len()) == original);
        assert_extraction_bounds(&mut file, capacity);
    }
}

fn boot_wim_iso_fixture(payload: &[u8]) -> Vec<u8> {
    windows_wim_iso_fixture(b"BOOT.WIM;1", payload)
}

fn windows_wim_iso_fixture(name: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut data = vec![0; 2048];
    data.extend_from_slice(payload);
    let (mut iso, _) = iso_fixture(&data);
    for (block, name, extent, size, flags) in [
        (18, b"SOURCES".as_slice(), 19u32, 2048u32, 2),
        (19, name, 20, payload.len() as u32, 0),
    ] {
        let length = 33 + name.len() + usize::from(name.len().is_multiple_of(2));
        let record = &mut iso[block * 2048..block * 2048 + length];
        record[0] = length as u8;
        record[2..6].copy_from_slice(&extent.to_le_bytes());
        record[6..10].copy_from_slice(&extent.to_be_bytes());
        record[10..14].copy_from_slice(&size.to_le_bytes());
        record[14..18].copy_from_slice(&size.to_be_bytes());
        record[25] = flags;
        record[28..32].copy_from_slice(&[1, 0, 0, 1]);
        record[32] = name.len() as u8;
        record[33..33 + name.len()].copy_from_slice(name);
    }
    iso
}

#[test]
fn extracts_windows_boot_wim_with_or_without_existing_sources() {
    use flintusk_image::{
        allocate_fat32, create_fat32_directory, extract_windows_boot_wim_to_fat32, format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    let payload: Vec<u8> = (0..513).map(|i| (i % 251) as u8).collect();
    for sources_exists in [false, true] {
        let mut source = tempfile::tempfile().unwrap();
        source.write_all(&boot_wim_iso_fixture(&payload)).unwrap();
        source.seek(SeekFrom::Start(123)).unwrap();
        let capacity = MIN_SECTORS * SECTOR;
        let mut file = fixture(capacity + 2 * SECTOR);
        let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
        let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
        assert_eq!(layout.sectors_per_cluster, 1);
        // Leave exactly enough clusters for the missing directory and payload.
        if sources_exists {
            assert_eq!(
                create_fat32_directory(&file, SECTOR, capacity, 2, "SOURCES").unwrap(),
                3
            );
        }
        let reserved = allocate_fat32(
            &file,
            SECTOR,
            capacity,
            u64::from(layout.cluster_count - 4) * SECTOR,
        )
        .unwrap()
        .unwrap();
        let sources_cluster = if sources_exists {
            3
        } else {
            reserved.first_cluster + reserved.cluster_count
        };
        let payload_cluster = layout.cluster_count;
        let sources_offset = root + u64::from(sources_cluster - 2) * SECTOR;
        let payload_offset = root + u64::from(payload_cluster - 2) * SECTOR;

        extract_windows_boot_wim_to_fat32(&mut source, &file, SECTOR, capacity).unwrap();

        assert_eq!(source.stream_position().unwrap(), 123);
        for (position, name, attributes, cluster, size) in [
            (root, b"SOURCES    ", 0x10, sources_cluster, 0u32),
            (
                sources_offset + 64,
                b"BOOT    WIM",
                0x20,
                payload_cluster,
                513,
            ),
        ] {
            let mut expected = [0; 32];
            expected[..11].copy_from_slice(name);
            expected[11] = attributes;
            expected[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
            expected[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
            expected[28..32].copy_from_slice(&size.to_le_bytes());
            assert_eq!(read_at(&mut file, position, 32), expected);
            assert_eq!(read_at(&mut file, position + 32, 32), [0; 32]);
        }
        assert_eq!(read_at(&mut file, payload_offset, payload.len()), payload);
        assert_eq!(read_at(&mut file, payload_offset + 513, 511), [0; 511]);
        assert_extraction_bounds(&mut file, capacity);
    }
}

#[test]
fn rejects_missing_empty_and_ambiguous_windows_boot_wim_without_writes() {
    use flintusk_image::{extract_windows_boot_wim_to_fat32, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    format_fat32(&mut file, SECTOR, capacity).unwrap();
    let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);
    let mut missing = boot_wim_iso_fixture(b"wim");
    missing[19 * 2048..20 * 2048].fill(0);
    let mut missing_sources = boot_wim_iso_fixture(b"wim");
    missing_sources[18 * 2048..19 * 2048].fill(0);
    let mut ambiguous = boot_wim_iso_fixture(b"wim");
    let start = 19 * 2048;
    let length = usize::from(ambiguous[start]);
    ambiguous.copy_within(start..start + length, start + length);
    let mut ambiguous_sources = boot_wim_iso_fixture(b"wim");
    let start = 18 * 2048;
    let length = usize::from(ambiguous_sources[start]);
    ambiguous_sources.copy_within(start..start + length, start + length);
    for (iso, kind) in [
        (missing, ErrorKind::NotFound),
        (missing_sources, ErrorKind::NotFound),
        (boot_wim_iso_fixture(&[]), ErrorKind::InvalidData),
        (ambiguous, ErrorKind::InvalidData),
        (ambiguous_sources, ErrorKind::InvalidData),
    ] {
        let mut source = tempfile::tempfile().unwrap();
        source.write_all(&iso).unwrap();
        source.seek(SeekFrom::Start(123)).unwrap();
        assert_eq!(
            extract_windows_boot_wim_to_fat32(&mut source, &file, SECTOR, capacity)
                .unwrap_err()
                .kind(),
            kind
        );
        assert_eq!(source.stream_position().unwrap(), 123);
        assert!(read_at(&mut file, 0, original.len()) == original);
        assert_extraction_bounds(&mut file, capacity);
    }
}

#[test]
fn rejects_windows_boot_wim_with_insufficient_clusters_without_writes() {
    use flintusk_image::{
        allocate_fat32, create_fat32_directory, extract_windows_boot_wim_to_fat32, format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    for sources_exists in [false, true] {
        let mut source = tempfile::tempfile().unwrap();
        source
            .write_all(&boot_wim_iso_fixture(&[0x42; 513]))
            .unwrap();
        source.seek(SeekFrom::Start(123)).unwrap();
        let capacity = MIN_SECTORS * SECTOR;
        let mut file = fixture(capacity + 2 * SECTOR);
        let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
        assert_eq!(layout.sectors_per_cluster, 1);
        if sources_exists {
            create_fat32_directory(&file, SECTOR, capacity, 2, "SOURCES").unwrap();
        }
        // Two free clusters without SOURCES, one with SOURCES.
        allocate_fat32(
            &file,
            SECTOR,
            capacity,
            u64::from(layout.cluster_count - 3) * SECTOR,
        )
        .unwrap();
        let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);
        assert_eq!(
            extract_windows_boot_wim_to_fat32(&mut source, &file, SECTOR, capacity)
                .unwrap_err()
                .kind(),
            ErrorKind::StorageFull
        );
        assert_eq!(source.stream_position().unwrap(), 123);
        assert!(read_at(&mut file, 0, original.len()) == original);
        assert_extraction_bounds(&mut file, capacity);
    }
}

fn multi_extent_install_wim_iso_fixture(payload: &[u8]) -> Vec<u8> {
    let mut iso = windows_wim_iso_fixture(b"INSTALL.WIM;1", &[0; 4 * 2048]);
    let start = 19 * 2048;
    let length = usize::from(iso[start]);
    iso.copy_within(start..start + length, start + length);
    for (record, extent, size, flags) in [
        (start, 23u32, 2048u32, 0x80),
        (start + length, 20, (payload.len() - 2048) as u32, 0),
    ] {
        iso[record + 2..record + 6].copy_from_slice(&extent.to_le_bytes());
        iso[record + 6..record + 10].copy_from_slice(&extent.to_be_bytes());
        iso[record + 10..record + 14].copy_from_slice(&size.to_le_bytes());
        iso[record + 14..record + 18].copy_from_slice(&size.to_be_bytes());
        iso[record + 25] = flags;
    }
    iso[23 * 2048..24 * 2048].copy_from_slice(&payload[..2048]);
    iso[20 * 2048..20 * 2048 + payload.len() - 2048].copy_from_slice(&payload[2048..]);
    iso
}

#[test]
fn extracts_windows_install_wim_preserving_boot_wim_and_rejects_duplicates() {
    use flintusk_image::{
        extract_windows_boot_wim_to_fat32, extract_windows_install_wim_to_fat32, format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    for (with_boot, multi_extent) in [(false, false), (true, false), (false, true), (true, true)] {
        let size = if multi_extent { 3073 } else { 1025 };
        let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let capacity = MIN_SECTORS * SECTOR;
        let mut file = fixture(capacity + 2 * SECTOR);
        let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
        let root = SECTOR + u64::from(layout.first_data_sector) * SECTOR;
        assert_eq!(layout.sectors_per_cluster, 1);
        let boot_payload = b"existing boot image";
        if with_boot {
            let mut boot = tempfile::tempfile().unwrap();
            boot.write_all(&boot_wim_iso_fixture(boot_payload)).unwrap();
            extract_windows_boot_wim_to_fat32(&mut boot, &file, SECTOR, capacity).unwrap();
        }
        let mut source = tempfile::tempfile().unwrap();
        let iso = if multi_extent {
            multi_extent_install_wim_iso_fixture(&payload)
        } else {
            windows_wim_iso_fixture(b"INSTALL.WIM;1", &payload)
        };
        source.write_all(&iso).unwrap();
        source.seek(SeekFrom::Start(123)).unwrap();
        file.seek(SeekFrom::Start(77)).unwrap();

        extract_windows_install_wim_to_fat32(&mut source, &file, SECTOR, capacity).unwrap();

        assert_eq!(source.stream_position().unwrap(), 123);
        assert_eq!(file.stream_position().unwrap(), 77);
        let sources = read_at(&mut file, root, 32);
        assert_eq!(&sources[..11], b"SOURCES    ");
        assert_eq!(sources[11], 0x10);
        assert_eq!(&sources[26..28], &3u16.to_le_bytes());
        assert_eq!(read_at(&mut file, root + 32, 32), [0; 32]);
        let sources_offset = root + SECTOR;
        if with_boot {
            let boot_entry = read_at(&mut file, sources_offset + 64, 32);
            assert_eq!(&boot_entry[..11], b"BOOT    WIM");
            assert_eq!(&boot_entry[26..28], &4u16.to_le_bytes());
            assert_eq!(
                &boot_entry[28..32],
                &(boot_payload.len() as u32).to_le_bytes()
            );
            assert_eq!(
                read_at(&mut file, root + 2 * SECTOR, boot_payload.len()),
                boot_payload
            );
        }
        let cluster = if with_boot { 5u16 } else { 4u16 };
        let entry_offset = sources_offset + if with_boot { 96 } else { 64 };
        let mut expected = [0; 32];
        expected[..11].copy_from_slice(b"INSTALL WIM");
        expected[11] = 0x20;
        expected[26..28].copy_from_slice(&cluster.to_le_bytes());
        expected[28..32].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        assert_eq!(read_at(&mut file, entry_offset, 32), expected);
        assert_eq!(read_at(&mut file, entry_offset + 32, 32), [0; 32]);
        let payload_offset = root + u64::from(cluster - 2) * SECTOR;
        assert_eq!(read_at(&mut file, payload_offset, payload.len()), payload);
        assert_eq!(
            read_at(&mut file, payload_offset + payload.len() as u64, 511),
            [0; 511]
        );
        assert_extraction_bounds(&mut file, capacity);

        let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);
        assert_eq!(
            extract_windows_install_wim_to_fat32(&mut source, &file, SECTOR, capacity)
                .unwrap_err()
                .kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(source.stream_position().unwrap(), 123);
        assert!(read_at(&mut file, 0, original.len()) == original);
    }
}

#[test]
fn rejects_invalid_windows_install_wim_without_writes() {
    use flintusk_image::{extract_windows_install_wim_to_fat32, format_fat32};
    use std::io::{Seek, SeekFrom, Write};

    let capacity = MIN_SECTORS * SECTOR;
    let mut file = fixture(capacity + 2 * SECTOR);
    format_fat32(&mut file, SECTOR, capacity).unwrap();
    let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);
    let mut multi_extent = windows_wim_iso_fixture(b"INSTALL.WIM;1", b"wim");
    multi_extent[19 * 2048 + 25] = 0x80;
    for (iso, kind) in [
        (boot_wim_iso_fixture(b"wim"), ErrorKind::NotFound),
        (
            windows_wim_iso_fixture(b"INSTALL.WIM;1", &[]),
            ErrorKind::InvalidData,
        ),
        (multi_extent, ErrorKind::InvalidData),
    ] {
        let mut source = tempfile::tempfile().unwrap();
        source.write_all(&iso).unwrap();
        source.seek(SeekFrom::Start(123)).unwrap();
        assert_eq!(
            extract_windows_install_wim_to_fat32(&mut source, &file, SECTOR, capacity)
                .unwrap_err()
                .kind(),
            kind
        );
        assert_eq!(source.stream_position().unwrap(), 123);
        assert!(read_at(&mut file, 0, original.len()) == original);
    }
}

#[test]
fn rejects_windows_install_wim_with_insufficient_clusters_without_writes() {
    use flintusk_image::{
        allocate_fat32, extract_windows_boot_wim_to_fat32, extract_windows_install_wim_to_fat32,
        format_fat32,
    };
    use std::io::{Seek, SeekFrom, Write};

    for with_boot in [false, true] {
        let capacity = MIN_SECTORS * SECTOR;
        let mut file = fixture(capacity + 2 * SECTOR);
        let layout = format_fat32(&mut file, SECTOR, capacity).unwrap();
        if with_boot {
            let mut boot = tempfile::tempfile().unwrap();
            boot.write_all(&boot_wim_iso_fixture(b"boot")).unwrap();
            extract_windows_boot_wim_to_fat32(&mut boot, &file, SECTOR, capacity).unwrap();
        }
        allocate_fat32(
            &file,
            SECTOR,
            capacity,
            u64::from(layout.cluster_count - 3) * SECTOR,
        )
        .unwrap();
        let original = read_at(&mut file, 0, (capacity + 2 * SECTOR) as usize);
        let mut source = tempfile::tempfile().unwrap();
        source
            .write_all(&windows_wim_iso_fixture(b"INSTALL.WIM;1", &[0x42; 513]))
            .unwrap();
        source.seek(SeekFrom::Start(123)).unwrap();
        assert_eq!(
            extract_windows_install_wim_to_fat32(&mut source, &file, SECTOR, capacity)
                .unwrap_err()
                .kind(),
            ErrorKind::StorageFull
        );
        assert_eq!(source.stream_position().unwrap(), 123);
        assert!(read_at(&mut file, 0, original.len()) == original);
    }
}

#[test]
fn rejects_invalid_multi_extent_install_wim_before_destination_changes() {
    use flintusk_image::{
        extract_windows_boot_wim_to_fat32, extract_windows_install_wim_to_fat32, format_fat32,
    };
    use std::io::{Read, Seek, SeekFrom, Write};

    const CAPACITY: u64 = MIN_SECTORS * SECTOR;

    fn check(
        mut source: impl Read + Seek,
        file: &mut std::fs::File,
        original: &[u8],
        kind: ErrorKind,
    ) {
        source.seek(SeekFrom::Start(123)).unwrap();
        file.seek(SeekFrom::Start(77)).unwrap();
        assert_eq!(
            extract_windows_install_wim_to_fat32(&mut source, file, SECTOR, CAPACITY)
                .unwrap_err()
                .kind(),
            kind
        );
        assert_eq!(source.stream_position().unwrap(), 123);
        assert_eq!(file.stream_position().unwrap(), 77);
        assert!(read_at(file, 0, original.len()) == original);
    }

    let valid = multi_extent_install_wim_iso_fixture(&[0x42; 3073]);
    let start = 19 * 2048;
    let final_record = start + usize::from(valid[start]);
    let mut overlapping = valid.clone();
    overlapping[final_record + 2..final_record + 6].copy_from_slice(&23u32.to_le_bytes());
    overlapping[final_record + 6..final_record + 10].copy_from_slice(&23u32.to_be_bytes());
    let mut incomplete = valid.clone();
    incomplete[final_record..20 * 2048].fill(0);
    let mut oversized = valid;
    let sectors = 23 + (1u32 << 21);
    oversized[16 * 2048 + 80..16 * 2048 + 84].copy_from_slice(&sectors.to_le_bytes());
    oversized[16 * 2048 + 84..16 * 2048 + 88].copy_from_slice(&sectors.to_be_bytes());
    let first_size = u32::MAX - 2047;
    oversized[start + 10..start + 14].copy_from_slice(&first_size.to_le_bytes());
    oversized[start + 14..start + 18].copy_from_slice(&first_size.to_be_bytes());
    oversized[final_record + 10..final_record + 14].copy_from_slice(&2048u32.to_le_bytes());
    oversized[final_record + 14..final_record + 18].copy_from_slice(&2048u32.to_be_bytes());
    for with_boot in [false, true] {
        let mut file = fixture(CAPACITY + 2 * SECTOR);
        format_fat32(&mut file, SECTOR, CAPACITY).unwrap();
        if with_boot {
            let mut boot = tempfile::tempfile().unwrap();
            boot.write_all(&boot_wim_iso_fixture(b"boot")).unwrap();
            extract_windows_boot_wim_to_fat32(&mut boot, &file, SECTOR, CAPACITY).unwrap();
        }
        let original = read_at(&mut file, 0, (CAPACITY + 2 * SECTOR) as usize);
        for iso in [&overlapping, &incomplete] {
            let mut source = tempfile::tempfile().unwrap();
            source.write_all(iso).unwrap();
            check(source, &mut file, &original, ErrorKind::InvalidData);
        }
        let source = VirtualFile::new(oversized.clone(), u64::from(sectors) * 2048);
        check(source, &mut file, &original, ErrorKind::InvalidInput);
    }
}
