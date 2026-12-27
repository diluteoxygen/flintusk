use crate::iso::{
    IsoEntry, IsoFileExtents, copy_iso_file, find_uefi_x64, find_windows_boot_wim,
    find_windows_install_wim_extents,
};
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;

pub(crate) mod batch;
pub(crate) mod names;

const SECTOR_SIZE: u64 = 512;
const RESERVED_SECTORS: u16 = 32;
const FAT_COUNT: u8 = 2;
const ENTRIES_PER_SECTOR: u64 = SECTOR_SIZE / 4;
const MIN_CLUSTERS: u64 = 65_525;
const MAX_CLUSTERS: u64 = 0x0fff_ffee;
const INITIAL_FAT_ENTRIES: [u8; 12] = [
    0xf8, 0xff, 0xff, 0x0f, 0xff, 0xff, 0xff, 0x0f, 0xff, 0xff, 0xff, 0x0f,
];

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

fn checked_partition(file: &File, offset: u64, capacity: u64) -> io::Result<(Fat32Layout, u32)> {
    let layout = fat32_layout(capacity)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    if !offset.is_multiple_of(SECTOR_SIZE)
        || offset
            .checked_add(capacity)
            .is_none_or(|end| end > metadata.len())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "partition is misaligned or outside the file",
        ));
    }
    let hidden_sectors = u32::try_from(offset / SECTOR_SIZE).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "partition offset exceeds FAT32 limit",
        )
    })?;

    if is_append_mode(file)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot modify FAT32 with an append-mode file handle",
        ));
    }

    Ok((layout, hidden_sectors))
}

/// Format a sector-aligned partition within an existing regular file.
/// Offsets and capacity are in bytes. Only filesystem metadata and the root
/// cluster are initialized. Invalid geometry is rejected before any writes.
/// The caller must ensure exclusive access to the file contents and length and
/// prevent changes to handle access flags throughout formatting. Positional writes
/// tolerate concurrent cursor movement through cloned handles, but on Windows may
/// also change the shared cursor.
pub fn format_fat32(file: &mut File, offset: u64, capacity: u64) -> io::Result<Fat32Layout> {
    let (layout, hidden_sectors) = checked_partition(file, offset, capacity)?;
    let boot = boot_sector(layout, hidden_sectors);
    let info = fsinfo_sector(layout.cluster_count - 1, 3);

    let mut reserved = [0; RESERVED_SECTORS as usize * 512];
    for start in [0, 6 * 512] {
        reserved[start..start + 512].copy_from_slice(&boot);
        reserved[start + 512..start + 1024].copy_from_slice(&info);
    }
    let mut position = offset;
    write_all_at(file, &reserved, &mut position)?;

    let mut first_fat_sector = [0; 512];
    first_fat_sector[..12].copy_from_slice(&INITIAL_FAT_ENTRIES);
    let zeros = [0; 32 * 1024];
    for _ in 0..layout.fat_count {
        write_all_at(file, &first_fat_sector, &mut position)?;
        let mut remaining = u64::from(layout.sectors_per_fat - 1) * SECTOR_SIZE;
        while remaining > 0 {
            let chunk = remaining.min(zeros.len() as u64) as usize;
            write_all_at(file, &zeros[..chunk], &mut position)?;
            remaining -= chunk as u64;
        }
    }
    write_all_at(
        file,
        &zeros[..usize::from(layout.sectors_per_cluster) * 512],
        &mut position,
    )?;
    Ok(layout)
}

/// A contiguous chain reserved for file data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fat32Allocation {
    pub first_cluster: u32,
    pub cluster_count: u32,
    pub data_offset: u64,
    pub capacity: u64,
}

/// Reserve enough contiguous clusters for size bytes in a partition initialized
/// by format_fat32. Empty requests return None. Supports sequential allocations
/// only; callers must exclusively control file contents, length and access flags.
/// Offsets and capacities are in bytes. Positional I/O may move the shared
/// cursor on Windows.
/// Validation errors leave metadata unchanged. On a write error the filesystem
/// may be partially updated and must be reformatted before further allocation.
pub fn allocate_fat32(
    file: &File,
    offset: u64,
    capacity: u64,
    size: u64,
) -> io::Result<Option<Fat32Allocation>> {
    let (layout, hidden_sectors) = checked_partition(file, offset, capacity)?;
    let free = allocation_metadata(file, offset, layout, hidden_sectors)?;
    let end = layout.cluster_count + 2;
    let first = end - free;
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected FAT32 allocation metadata",
        )
    };

    let cluster_bytes = u64::from(layout.sectors_per_cluster) * SECTOR_SIZE;
    let count = size.div_ceil(cluster_bytes);
    if count > u64::from(free) {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "insufficient FAT32 clusters",
        ));
    }
    if count == 0 {
        return Ok(None);
    }
    let count = count as u32;
    let next = first + count;
    let fat_start = offset + u64::from(layout.reserved_sectors) * SECTOR_SIZE;
    let fat_bytes = u64::from(layout.sectors_per_fat) * SECTOR_SIZE;
    let fats = [fat_start, fat_start + fat_bytes];
    let mut buffer = [0; 32 * 1024];
    for fat in fats {
        read_exact_at(file, &mut buffer[..12], fat)?;
        if buffer[..12] != INITIAL_FAT_ENTRIES {
            return Err(invalid());
        }
        let mut position = fat + u64::from(first) * 4;
        let mut remaining = u64::from(count) * 4;
        while remaining > 0 {
            let bytes = remaining.min(buffer.len() as u64) as usize;
            read_exact_at(file, &mut buffer[..bytes], position)?;
            if buffer[..bytes].iter().any(|&byte| byte != 0) {
                return Err(invalid());
            }
            position += bytes as u64;
            remaining -= bytes as u64;
        }
    }

    for fat in fats {
        let mut position = fat + u64::from(first) * 4;
        let mut cluster = first;
        while cluster < next {
            let entries = (next - cluster).min((buffer.len() / 4) as u32);
            for entry in buffer[..entries as usize * 4].chunks_exact_mut(4) {
                cluster += 1;
                let link = if cluster == next {
                    0x0fff_ffff
                } else {
                    cluster
                };
                entry.copy_from_slice(&link.to_le_bytes());
            }
            write_all_at(file, &buffer[..entries as usize * 4], &mut position)?;
        }
    }
    let info = fsinfo_sector(free - count, if next == end { u32::MAX } else { next });
    for relative in [1, 7] {
        write_all_at(file, &info, &mut (offset + relative * SECTOR_SIZE))?;
    }
    Ok(Some(Fat32Allocation {
        first_cluster: first,
        cluster_count: count,
        data_offset: offset
            + u64::from(layout.first_data_sector) * SECTOR_SIZE
            + u64::from(first - 2) * cluster_bytes,
        capacity: u64::from(count) * cluster_bytes,
    }))
}

fn allocation_metadata(
    file: &File,
    offset: u64,
    layout: Fat32Layout,
    hidden_sectors: u32,
) -> io::Result<u32> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected FAT32 allocation metadata",
        )
    };
    let mut sector = [0; 512];
    let boot = boot_sector(layout, hidden_sectors);
    for relative in [0, 6] {
        read_exact_at(file, &mut sector, offset + relative * SECTOR_SIZE)?;
        if sector != boot {
            return Err(invalid());
        }
    }

    read_exact_at(file, &mut sector, offset + SECTOR_SIZE)?;
    let free = u32::from_le_bytes(sector[488..492].try_into().unwrap());
    let end = layout.cluster_count + 2;
    if free > layout.cluster_count - 1 {
        return Err(invalid());
    }
    let first = end - free;
    let hint = if free == 0 { u32::MAX } else { first };
    let info = fsinfo_sector(free, hint);
    if sector != info {
        return Err(invalid());
    }
    read_exact_at(file, &mut sector, offset + 7 * SECTOR_SIZE)?;
    if sector != info {
        return Err(invalid());
    }

    Ok(free)
}

/// Create a regular file entry in the single-cluster root of a partition made
/// by format_fat32. Names are uppercase ASCII 8.3, with an optional extension.
/// The caller must exclusively control the file and supply an unused allocation
/// from allocate_fat32 (None for an empty file). Validation precedes all writes.
/// On a write error, reformat before continuing. Positional I/O may move the
/// shared cursor on Windows.
pub fn create_fat32_root_entry(
    file: &File,
    offset: u64,
    capacity: u64,
    name: &str,
    allocation: Option<Fat32Allocation>,
    size: u64,
) -> io::Result<()> {
    create_fat32_entry(file, offset, capacity, 2, name, allocation, size)
}

/// Create a regular file entry under an existing single-cluster directory.
/// Parent cluster 2 denotes the root. Names, allocation ownership, exclusive
/// access and write error handling follow create_fat32_root_entry.
pub fn create_fat32_entry(
    file: &File,
    offset: u64,
    capacity: u64,
    parent: u32,
    name: &str,
    allocation: Option<Fat32Allocation>,
    size: u64,
) -> io::Result<()> {
    let name = short_name(name)?;
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "inconsistent FAT32 file allocation",
        )
    };
    let size = u32::try_from(size).map_err(|_| invalid())?;
    let (layout, hidden_sectors) = checked_partition(file, offset, capacity)?;
    let free = allocation_metadata(file, offset, layout, hidden_sectors)?;
    let cluster_bytes = u64::from(layout.sectors_per_cluster) * SECTOR_SIZE;
    let root = offset + u64::from(layout.first_data_sector) * SECTOR_SIZE;
    let allocated_end = layout.cluster_count + 2 - free;
    let first = match allocation {
        None if size == 0 => 0,
        Some(chain) if size != 0 => {
            let count = u64::from(size).div_ceil(cluster_bytes);
            if chain.first_cluster < 3
                || chain.cluster_count as u64 != count
                || chain
                    .first_cluster
                    .checked_add(chain.cluster_count)
                    .is_none_or(|end| end > allocated_end)
                || chain.capacity != count * cluster_bytes
                || chain.data_offset != root + u64::from(chain.first_cluster - 2) * cluster_bytes
            {
                return Err(invalid());
            }
            chain.first_cluster
        }
        _ => return Err(invalid()),
    };

    let fat_start = offset + u64::from(layout.reserved_sectors) * SECTOR_SIZE;
    let fat_bytes = u64::from(layout.sectors_per_fat) * SECTOR_SIZE;
    let mut buffer = [0; 32 * 1024];
    for fat in [fat_start, fat_start + fat_bytes] {
        if let Some(chain) = allocation {
            validate_file_chain(file, fat, first, chain.cluster_count, &mut buffer)?;
        }
    }

    let referenced = validate_directory_tree(file, offset, layout, allocated_end, parent)?;
    let position = root + u64::from(parent - 2) * cluster_bytes;
    let directory = &mut buffer[..cluster_bytes as usize];
    read_exact_at(file, directory, position)?;
    let slot = directory_entry_slot(directory, &name, first)?;
    if let Some(chain) = allocation {
        let end = first + chain.cluster_count;
        if referenced
            .iter()
            .any(|&cluster| (first..end).contains(&cluster))
        {
            return Err(invalid());
        }
    }
    let entry = short_entry(&name, 0x20, first, size);
    publish_directory_entry(file, position, directory, slot, &entry)
}

fn validate_file_chain(
    file: &File,
    fat: u64,
    first: u32,
    count: u32,
    buffer: &mut [u8],
) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "inconsistent FAT32 file allocation",
        )
    };
    // A file must start at a chain boundary, even if a suffix fits its size.
    read_exact_at(file, &mut buffer[..4], fat + u64::from(first - 1) * 4)?;
    if buffer[..4] != 0x0fff_ffffu32.to_le_bytes() {
        return Err(invalid());
    }
    validate_file_links(file, fat, first, count, buffer)
}

fn validate_file_links(
    file: &File,
    fat: u64,
    first: u32,
    count: u32,
    buffer: &mut [u8],
) -> io::Result<()> {
    let end = first + count;
    let mut cluster = first;
    while cluster < end {
        let entries = (end - cluster).min((buffer.len() / 4) as u32);
        let bytes = &mut buffer[..entries as usize * 4];
        read_exact_at(file, bytes, fat + u64::from(cluster) * 4)?;
        for entry in bytes.chunks_exact(4) {
            cluster += 1;
            let expected = if cluster == end { 0x0fff_ffff } else { cluster };
            if entry != expected.to_le_bytes() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "inconsistent FAT32 file allocation",
                ));
            }
        }
    }
    Ok(())
}

fn short_entry(name: &[u8; 11], attributes: u8, first: u32, size: u32) -> [u8; 32] {
    let mut entry = [0; 32];
    entry[..11].copy_from_slice(name);
    entry[11] = attributes;
    entry[20..22].copy_from_slice(&((first >> 16) as u16).to_le_bytes());
    entry[26..28].copy_from_slice(&(first as u16).to_le_bytes());
    entry[28..32].copy_from_slice(&size.to_le_bytes());
    entry
}

fn publish_directory_entry(
    file: &File,
    position: u64,
    directory: &[u8],
    slot: usize,
    entry: &[u8; 32],
) -> io::Result<()> {
    // Preserve the end marker when consuming an unused slot with stale data after it.
    if directory[slot] == 0 && directory.get(slot + 32).is_some_and(|&byte| byte != 0) {
        write_all_at(file, &[0], &mut (position + slot as u64 + 32))?;
    }
    write_all_at(file, entry, &mut (position + slot as u64))
}

/// Create an empty directory in the single-cluster root of a partition made
/// by format_fat32, using an uppercase ASCII 8.3 name. The caller must
/// exclusively control file contents, length and access flags. The child cluster
/// is initialized before the root entry is written. On a write error, reformat
/// before continuing. Positional I/O may move the shared cursor on Windows.
pub fn create_fat32_root_directory(
    file: &File,
    offset: u64,
    capacity: u64,
    name: &str,
) -> io::Result<()> {
    create_fat32_directory(file, offset, capacity, 2, name).map(|_| ())
}

/// Create an empty directory under an existing single-cluster directory in a
/// partition made by format_fat32. Parent cluster 2 denotes the root. Returns
/// the new directory's cluster number for subsequent nested creation.
/// Names, exclusive access and write error handling follow
/// create_fat32_root_directory.
pub fn create_fat32_directory(
    file: &File,
    offset: u64,
    capacity: u64,
    parent: u32,
    name: &str,
) -> io::Result<u32> {
    let name = short_name(name)?;
    let (layout, hidden_sectors) = checked_partition(file, offset, capacity)?;
    let free = allocation_metadata(file, offset, layout, hidden_sectors)?;
    let cluster_bytes = u64::from(layout.sectors_per_cluster) * SECTOR_SIZE;
    let root = offset + u64::from(layout.first_data_sector) * SECTOR_SIZE;
    let allocated_end = layout.cluster_count + 2 - free;
    validate_directory_tree(file, offset, layout, allocated_end, parent)?;
    let parent_offset = root + u64::from(parent - 2) * cluster_bytes;
    let mut buffer = [0; 32 * 1024];
    let directory = &mut buffer[..cluster_bytes as usize];
    read_exact_at(file, directory, parent_offset)?;
    let slot = directory_entry_slot(directory, &name, 0)?;
    let chain =
        allocate_fat32(file, offset, capacity, cluster_bytes)?.expect("nonempty allocation");
    let mut child = [0; 32 * 1024];
    child[..32].copy_from_slice(&short_entry(b".          ", 0x10, chain.first_cluster, 0));
    // FAT encodes the root parent as cluster zero, even on FAT32.
    let parent_ref = if parent == 2 { 0 } else { parent };
    child[32..64].copy_from_slice(&short_entry(b"..         ", 0x10, parent_ref, 0));
    let mut position = chain.data_offset;
    write_all_at(file, &child[..cluster_bytes as usize], &mut position)?;
    let entry = short_entry(&name, 0x10, chain.first_cluster, 0);
    publish_directory_entry(file, parent_offset, directory, slot, &entry)?;
    Ok(chain.first_cluster)
}

fn validate_directory_tree(
    file: &File,
    offset: u64,
    layout: Fat32Layout,
    allocated_end: u32,
    parent: u32,
) -> io::Result<HashSet<u32>> {
    validate_tree(file, offset, layout, allocated_end, parent, None)
        .map(|(referenced, _)| referenced)
}

fn fat_link(file: &File, fat: u64, cluster: u32) -> io::Result<u32> {
    let mut word = [0; 4];
    read_exact_at(file, &mut word, fat + u64::from(cluster) * 4)?;
    Ok(u32::from_le_bytes(word))
}

fn read_directory_chain(
    file: &File,
    root: u64,
    fat: u64,
    cluster_bytes: u64,
    first: u32,
    allocated_end: u32,
) -> io::Result<(Vec<u32>, Vec<u8>)> {
    let mut clusters = Vec::new();
    let mut bytes = Vec::new();
    let mut current = first;
    loop {
        if !(2..allocated_end).contains(&current)
            || bytes.len() + cluster_bytes as usize > 65_536 * 32
        {
            return Err(crate::invalid("invalid or excessive FAT32 directory chain"));
        }
        clusters.push(current);
        let start = bytes.len();
        bytes.resize(start + cluster_bytes as usize, 0);
        read_exact_at(
            file,
            &mut bytes[start..],
            root + u64::from(current - 2) * cluster_bytes,
        )?;
        let next = fat_link(file, fat, current)?;
        if next == 0x0fff_ffff {
            return Ok((clusters, bytes));
        }
        if next <= current {
            return Err(crate::invalid("non-forward FAT32 directory link"));
        }
        current = next;
    }
}

/// Check both allocation maps. The directory walk must additionally account
/// for each non-sequential link returned here before allowing mutation.
pub(crate) fn validate_allocation_maps(
    fat_start: u64,
    layout: Fat32Layout,
    allocated_end: u32,
    growth: bool,
    mut read: impl FnMut(&mut [u8], u64) -> io::Result<()>,
) -> io::Result<(HashSet<u32>, HashSet<u32>)> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid FAT32 allocation map");
    let fat_bytes = u64::from(layout.sectors_per_fat) * SECTOR_SIZE;
    // In extended mode only reachable directories may jump forward to an
    // appended run. A jump target cannot also have a sequential predecessor.
    let mut jumps = HashSet::new();
    let mut targets = HashSet::new();
    let fats = [fat_start, fat_start + fat_bytes];
    let mut buffer = [0; 32 * 1024];
    let mut mirror = [0; 32 * 1024];
    for fat in fats {
        read(&mut buffer[..12], fat)?;
        let reserved = if growth { 8 } else { 12 };
        if buffer[..reserved] != INITIAL_FAT_ENTRIES[..reserved] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected FAT32 root chain",
            ));
        }
    }
    let mut cluster = if growth { 2 } else { 3 };
    while cluster < allocated_end {
        let entries = (allocated_end - cluster).min((buffer.len() / 4) as u32);
        let bytes = &mut buffer[..entries as usize * 4];
        let other = &mut mirror[..bytes.len()];
        read(bytes, fats[0] + u64::from(cluster) * 4)?;
        read(other, fats[1] + u64::from(cluster) * 4)?;
        if bytes != other {
            return Err(invalid());
        }
        for entry in bytes.chunks_exact(4) {
            let link = u32::from_le_bytes(entry.try_into().unwrap());
            if link != 0x0fff_ffff {
                if link <= cluster || link >= allocated_end || targets.contains(&link) {
                    return Err(invalid());
                }
                if link != cluster + 1 {
                    if !growth || jumps.len() >= 131_072 {
                        return Err(invalid());
                    }
                    jumps.insert(cluster);
                    targets.insert(link);
                }
            }
            cluster += 1;
        }
    }
    let end = layout.cluster_count + 2;
    for fat in fats {
        let mut cluster = allocated_end;
        while cluster < end {
            let entries = (end - cluster).min((buffer.len() / 4) as u32);
            let bytes = &mut buffer[..entries as usize * 4];
            read(bytes, fat + u64::from(cluster) * 4)?;
            if bytes.iter().any(|&byte| byte != 0) {
                return Err(invalid());
            }
            cluster += entries;
        }
    }
    Ok((jumps, targets))
}

/// Return live references and the bytes occupied by all reachable directory chains.
/// Without a growth limit, use legacy single-cluster checks and charge no bytes.
fn validate_tree(
    file: &File,
    offset: u64,
    layout: Fat32Layout,
    allocated_end: u32,
    parent: u32,
    growth_limit: Option<usize>,
) -> io::Result<(HashSet<u32>, usize)> {
    let growth = growth_limit.is_some();
    let cluster_bytes = u64::from(layout.sectors_per_cluster) * SECTOR_SIZE;
    let root = offset + u64::from(layout.first_data_sector) * SECTOR_SIZE;
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid FAT32 parent directory",
        )
    };
    if parent < 2 || parent >= allocated_end {
        return Err(invalid());
    }
    let fat = offset + u64::from(layout.reserved_sectors) * SECTOR_SIZE;
    let (mut jumps, targets) =
        validate_allocation_maps(fat, layout, allocated_end, growth, |bytes, at| {
            read_exact_at(file, bytes, at)
        })?;
    let mut buffer = [0; 32 * 1024];
    let mut mirror = [0; 32 * 1024];
    // Walk every reachable directory before modifying metadata. Each nonzero live
    // reference must be unique and allocated, including regular file entries.
    // Directory clusters are queued only once, bounding traversal by the
    // allocated cluster count even when directory entries form a cycle.
    let mut referenced = HashSet::from([2]);
    let mut pending = vec![(2, 0)];
    let mut found_parent = false;
    let mut directory_bytes = 0usize;
    while let Some((current, ancestor)) = pending.pop() {
        let chain;
        let directory = if let Some(limit) = growth_limit {
            chain = read_directory_chain(file, root, fat, cluster_bytes, current, allocated_end)?;
            if chain.1.len() > limit - directory_bytes {
                return Err(invalid());
            }
            directory_bytes += chain.1.len();
            for pair in chain.0.windows(2) {
                jumps.remove(&pair[0]);
            }
            names::Names::read(&chain.1, names::Fat32Names::Long, false)?;
            chain.1.as_slice()
        } else {
            let bytes = &mut buffer[..cluster_bytes as usize];
            read_exact_at(file, bytes, root + u64::from(current - 2) * cluster_bytes)?;
            &bytes[..]
        };
        let entries = if current == 2 {
            directory
        } else {
            if !growth {
                let mut links = [0; 8];
                read_exact_at(file, &mut links, fat + u64::from(current - 1) * 4)?;
                if links[..4] != 0x0fff_ffffu32.to_le_bytes()
                    || links[4..] != 0x0fff_ffffu32.to_le_bytes()
                {
                    return Err(invalid());
                }
            }
            let parent_ref = if ancestor == 2 { 0 } else { ancestor };
            if directory[..32] != short_entry(b".          ", 0x10, current, 0)
                || directory[32..64] != short_entry(b"..         ", 0x10, parent_ref, 0)
            {
                return Err(invalid());
            }
            &directory[64..]
        };
        found_parent |= current == parent;
        for entry in entries.chunks_exact(32).take_while(|entry| entry[0] != 0) {
            if entry[0] == 0xe5 || entry[11] == 0x0f {
                continue;
            }
            let cluster = entry_cluster(entry);
            if cluster != 0
                && (cluster < 3 || cluster >= allocated_end || !referenced.insert(cluster))
            {
                return Err(invalid());
            }
            if growth
                && cluster != 0
                && (targets.contains(&cluster) || fat_link(file, fat, cluster - 1)? == cluster)
            {
                return Err(invalid());
            }
            if entry[11] & 0x10 != 0 {
                if entry[11] != 0x10 || cluster <= current || entry[0] == b'.' {
                    return Err(invalid());
                }
                pending.push((cluster, current));
            } else {
                let size = u32::from_le_bytes(entry[28..32].try_into().unwrap());
                let count = u64::from(size).div_ceil(cluster_bytes) as u32;
                if count == 0 {
                    if cluster != 0 {
                        return Err(invalid());
                    }
                } else {
                    if cluster == 0 || count > allocated_end - cluster {
                        return Err(invalid());
                    }
                    if growth {
                        validate_file_links(file, fat, cluster, count, &mut mirror)?;
                    } else {
                        validate_file_chain(file, fat, cluster, count, &mut mirror)?;
                    }
                }
            }
        }
    }
    if !found_parent || !jumps.is_empty() {
        return Err(invalid());
    }
    Ok((referenced, directory_bytes))
}

fn entry_cluster(entry: &[u8]) -> u32 {
    (u32::from(u16::from_le_bytes([entry[20], entry[21]])) << 16)
        | u32::from(u16::from_le_bytes([entry[26], entry[27]]))
}

fn directory_entry_slot(directory: &[u8], name: &[u8; 11], first: u32) -> io::Result<usize> {
    let mut slot = None;
    for (index, entry) in directory.chunks_exact(32).enumerate() {
        match entry[0] {
            0 => {
                slot.get_or_insert(index);
                break;
            }
            0xe5 => {
                slot.get_or_insert(index);
            }
            _ if entry[11] == 0x0f => {}
            _ => {
                if entry[..11].eq_ignore_ascii_case(name) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "FAT32 name already exists",
                    ));
                }
                let cluster = entry_cluster(entry);
                if first != 0 && cluster == first {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "inconsistent FAT32 file allocation",
                    ));
                }
            }
        }
    }
    slot.map(|index| index * 32)
        .ok_or_else(|| io::Error::new(io::ErrorKind::StorageFull, "FAT32 directory is full"))
}

/// Extract one contiguous ISO file into a formatted FAT32 root under the supplied
/// uppercase short name. The source must remain stable and distinct from the
/// destination, whose contents, length and access flags must be exclusively
/// controlled. The directory entry is written only after copying succeeds.
/// A failed copy may leave data in free clusters, but does not reserve them.
/// Successful extraction zeros unused bytes in the final allocated cluster.
/// Reformat before continuing after a metadata write error.
pub fn extract_iso_file_to_fat32<R: Read + Seek>(
    source: &mut R,
    entry: &IsoEntry,
    file: &File,
    offset: u64,
    capacity: u64,
    name: &str,
) -> io::Result<()> {
    extract_iso_file_to_fat32_directory(source, entry, file, offset, capacity, 2, name)
}

/// Extract an ISO file into a root-reachable single-cluster FAT32 directory.
/// Parent cluster 2 denotes the root. Source, exclusive access, and error
/// handling requirements follow extract_iso_file_to_fat32.
pub fn extract_iso_file_to_fat32_directory<R: Read + Seek>(
    source: &mut R,
    entry: &IsoEntry,
    file: &File,
    offset: u64,
    capacity: u64,
    parent: u32,
    name: &str,
) -> io::Result<()> {
    extract_iso_extents_to_fat32_directory(
        source,
        std::slice::from_ref(entry),
        file,
        offset,
        capacity,
        parent,
        name,
    )
}

fn extract_iso_extents_to_fat32_directory<R: Read + Seek>(
    source: &mut R,
    extents: &[IsoEntry],
    file: &File,
    offset: u64,
    capacity: u64,
    parent: u32,
    name: &str,
) -> io::Result<()> {
    let encoded_name = short_name(name)?;
    let size_bytes = extents.iter().try_fold(0u64, |total, entry| {
        total
            .checked_add(entry.size_bytes)
            .filter(|&size| !entry.is_dir && size <= u64::from(u32::MAX))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected an ISO file within the FAT32 file size limit",
                )
            })
    })?;
    let (layout, hidden_sectors) = checked_partition(file, offset, capacity)?;
    let free = allocation_metadata(file, offset, layout, hidden_sectors)?;
    let allocated_end = layout.cluster_count + 2 - free;
    validate_directory_tree(file, offset, layout, allocated_end, parent)?;
    let root = offset + u64::from(layout.first_data_sector) * SECTOR_SIZE;
    let cluster_bytes = u64::from(layout.sectors_per_cluster) * SECTOR_SIZE;
    let position = root + u64::from(parent - 2) * cluster_bytes;
    let mut directory = [0; 32 * 1024];
    let directory = &mut directory[..cluster_bytes as usize];
    read_exact_at(file, directory, position)?;
    directory_entry_slot(directory, &encoded_name, 0)?;

    if size_bytes.div_ceil(cluster_bytes) > u64::from(free) {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "insufficient FAT32 clusters",
        ));
    }
    if size_bytes != 0 {
        // The validated free clusters remain available under exclusive access
        // until copying succeeds and their FAT chain is committed.
        let data_offset = root + u64::from(allocated_end - 2) * cluster_bytes;
        let mut writer = Fat32DataWriter::new(file, data_offset, size_bytes)?;
        for entry in extents {
            copy_iso_file(source, entry, &mut writer)?;
        }
        let padding = size_bytes.next_multiple_of(cluster_bytes) - size_bytes;
        if padding != 0 {
            let mut position = data_offset + size_bytes;
            write_all_at(file, &[0; 32 * 1024][..padding as usize], &mut position)?;
        }
    } else {
        for entry in extents {
            copy_iso_file(source, entry, &mut io::sink())?;
        }
    }
    let allocation = allocate_fat32(file, offset, capacity, size_bytes)?;
    create_fat32_entry(file, offset, capacity, parent, name, allocation, size_bytes)
}

/// Extract EFI/BOOT/BOOTX64.EFI from an ISO into a formatted FAT32 partition,
/// reusing valid existing directories and creating missing ones. A missing ISO
/// path returns NotFound.
/// Malformed ISO paths, empty loaders and insufficient cluster capacity are
/// rejected before modifying the destination.
/// The source cursor is restored on success or error. Source stability,
/// exclusive destination access, and write error handling follow
/// extract_iso_file_to_fat32.
pub fn extract_uefi_x64_to_fat32<R: Read + Seek>(
    source: &mut R,
    file: &File,
    offset: u64,
    capacity: u64,
) -> io::Result<()> {
    let entry = find_uefi_x64(source)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "ISO has no x64 UEFI loader"))?;
    if entry.size_bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty x64 UEFI loader",
        ));
    }
    let (layout, hidden_sectors) = checked_partition(file, offset, capacity)?;
    let free = allocation_metadata(file, offset, layout, hidden_sectors)?;
    let cluster_bytes = u64::from(layout.sectors_per_cluster) * SECTOR_SIZE;
    let allocated_end = layout.cluster_count + 2 - free;
    validate_directory_tree(file, offset, layout, allocated_end, 2)?;
    let root = offset + u64::from(layout.first_data_sector) * SECTOR_SIZE;
    let mut buffer = [0; 32 * 1024];
    let directory = &mut buffer[..cluster_bytes as usize];
    read_exact_at(file, directory, root)?;
    let efi = existing_directory(directory, b"EFI        ")?;
    let boot = if let Some(efi) = efi {
        read_exact_at(file, directory, root + u64::from(efi - 2) * cluster_bytes)?;
        existing_directory(directory, b"BOOT       ")?
    } else {
        None
    };
    if let Some(boot) = boot {
        read_exact_at(file, directory, root + u64::from(boot - 2) * cluster_bytes)?;
        directory_entry_slot(directory, b"BOOTX64 EFI", 0)?;
    }
    let required = u64::from(efi.is_none())
        + u64::from(boot.is_none())
        + entry.size_bytes.div_ceil(cluster_bytes);
    if required > u64::from(free) {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "insufficient FAT32 clusters",
        ));
    }
    let efi = match efi {
        Some(cluster) => cluster,
        None => create_fat32_directory(file, offset, capacity, 2, "EFI")?,
    };
    let boot = match boot {
        Some(cluster) => cluster,
        None => create_fat32_directory(file, offset, capacity, efi, "BOOT")?,
    };
    extract_iso_file_to_fat32_directory(source, &entry, file, offset, capacity, boot, "BOOTX64.EFI")
}

/// Extract SOURCES/BOOT.WIM from an ISO into a formatted FAT32 partition,
/// reusing a valid existing SOURCES directory or creating it if missing.
/// Missing ISO paths return NotFound. Malformed paths, empty files and
/// insufficient cluster capacity are rejected before modifying the destination.
/// The source cursor is restored on success or error. Source stability,
/// exclusive destination access, and write error handling follow
/// extract_iso_file_to_fat32.
pub fn extract_windows_boot_wim_to_fat32<R: Read + Seek>(
    source: &mut R,
    file: &File,
    offset: u64,
    capacity: u64,
) -> io::Result<()> {
    let entry = find_windows_boot_wim(source)?.map(|entry| IsoFileExtents {
        size_bytes: entry.size_bytes,
        extents: vec![entry],
    });
    extract_windows_wim_to_fat32(source, entry, file, offset, capacity, "BOOT.WIM")
}

/// Extract SOURCES/INSTALL.WIM from an ISO into a formatted FAT32 partition.
/// Supports single- and multi-extent files within the FAT32 file size limit.
/// Reuses SOURCES if present, preserving existing files. Validation, cursor
/// restoration and access requirements follow extract_windows_boot_wim_to_fat32.
pub fn extract_windows_install_wim_to_fat32<R: Read + Seek>(
    source: &mut R,
    file: &File,
    offset: u64,
    capacity: u64,
) -> io::Result<()> {
    let entry = find_windows_install_wim_extents(source)?;
    extract_windows_wim_to_fat32(source, entry, file, offset, capacity, "INSTALL.WIM")
}

fn extract_windows_wim_to_fat32<R: Read + Seek>(
    source: &mut R,
    entry: Option<IsoFileExtents>,
    file: &File,
    offset: u64,
    capacity: u64,
    name: &str,
) -> io::Result<()> {
    let entry = entry.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("ISO has no Windows {}", name.to_ascii_lowercase()),
        )
    })?;
    if entry.size_bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("empty Windows {}", name.to_ascii_lowercase()),
        ));
    }
    if entry.size_bytes > u64::from(u32::MAX) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an ISO file within the FAT32 file size limit",
        ));
    }
    let encoded_name = short_name(name)?;
    let (layout, hidden_sectors) = checked_partition(file, offset, capacity)?;
    let free = allocation_metadata(file, offset, layout, hidden_sectors)?;
    let cluster_bytes = u64::from(layout.sectors_per_cluster) * SECTOR_SIZE;
    let allocated_end = layout.cluster_count + 2 - free;
    validate_directory_tree(file, offset, layout, allocated_end, 2)?;
    let root = offset + u64::from(layout.first_data_sector) * SECTOR_SIZE;
    let mut buffer = [0; 32 * 1024];
    let directory = &mut buffer[..cluster_bytes as usize];
    read_exact_at(file, directory, root)?;
    let sources = existing_directory(directory, b"SOURCES    ")?;
    if let Some(sources) = sources {
        read_exact_at(
            file,
            directory,
            root + u64::from(sources - 2) * cluster_bytes,
        )?;
        directory_entry_slot(directory, &encoded_name, 0)?;
    }
    let required = u64::from(sources.is_none()) + entry.size_bytes.div_ceil(cluster_bytes);
    if required > u64::from(free) {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "insufficient FAT32 clusters",
        ));
    }
    let sources = match sources {
        Some(cluster) => cluster,
        None => create_fat32_directory(file, offset, capacity, 2, "SOURCES")?,
    };
    extract_iso_extents_to_fat32_directory(
        source,
        &entry.extents,
        file,
        offset,
        capacity,
        sources,
        name,
    )
}

fn existing_directory(directory: &[u8], name: &[u8; 11]) -> io::Result<Option<u32>> {
    let mut found = None;
    for entry in directory.chunks_exact(32).take_while(|entry| entry[0] != 0) {
        if entry[0] == 0xe5 || entry[11] == 0x0f || !entry[..11].eq_ignore_ascii_case(name) {
            continue;
        }
        if found.is_some() || entry[11] != 0x10 || entry[28..32] != [0; 4] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid or ambiguous FAT32 directory",
            ));
        }
        found = Some(entry_cluster(entry));
    }
    if found.is_none() {
        directory_entry_slot(directory, name, 0)?;
    }
    Ok(found)
}

pub(crate) fn short_name(name: &str) -> io::Result<[u8; 11]> {
    let (base, extension) = name.split_once('.').unwrap_or((name, ""));
    let valid = |part: &str| {
        part.bytes().all(|byte| {
            byte.is_ascii_uppercase()
                || byte.is_ascii_digit()
                || b"$%'-_@~`!(){}^#&".contains(&byte)
        })
    };
    if base.is_empty()
        || base.len() > 8
        || extension.len() > 3
        || name.ends_with('.')
        || !valid(base)
        || !valid(extension)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an uppercase FAT32 short name",
        ));
    }
    let mut result = [b' '; 11];
    result[..base.len()].copy_from_slice(base.as_bytes());
    result[8..8 + extension.len()].copy_from_slice(extension.as_bytes());
    Ok(result)
}

pub(crate) fn fsinfo_sector(free: u32, next: u32) -> [u8; 512] {
    let mut info = [0; 512];
    info[..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    info[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    info[488..492].copy_from_slice(&free.to_le_bytes());
    info[492..496].copy_from_slice(&next.to_le_bytes());
    info[508..].copy_from_slice(&0xaa55_0000u32.to_le_bytes());

    info
}

fn read_exact_at(file: &File, mut bytes: &mut [u8], mut position: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        #[cfg(unix)]
        let result = file.read_at(bytes, position);
        #[cfg(windows)]
        let result = file.seek_read(bytes, position);
        match result {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                position += read as u64;
                bytes = &mut bytes[read..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Sequential writer for a caller-allocated contiguous FAT32 data region.
/// Offsets and capacity are in bytes. The caller must ensure that the region
/// belongs to the intended file and that the backing file's contents, length and
/// access flags are exclusively controlled throughout the write. Positional
/// writes tolerate shared cursor movement, but may move the cursor on Windows.
/// A write exceeding the remaining capacity fails before writing any bytes of
/// that buffer. Earlier successful writes remain in the region.
#[derive(Debug)]
pub struct Fat32DataWriter<'a> {
    file: &'a File,
    position: u64,
    end: u64,
}

impl<'a> Fat32DataWriter<'a> {
    pub fn new(file: &'a File, offset: u64, capacity: u64) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        let end = offset
            .checked_add(capacity)
            .filter(|&end| end <= metadata.len())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "data region outside the file")
            })?;
        if is_append_mode(file)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot write data with an append-mode file handle",
            ));
        }
        Ok(Self {
            file,
            position: offset,
            end,
        })
    }
}

impl Write for Fat32DataWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.end - self.position {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write exceeds FAT32 data region capacity",
            ));
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let written = write_at(self.file, bytes, self.position)?;
        self.position += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn write_at(file: &File, bytes: &[u8], position: u64) -> io::Result<usize> {
    #[cfg(unix)]
    return file.write_at(bytes, position);
    #[cfg(windows)]
    return file.seek_write(bytes, position);
}

fn write_all_at(file: &File, mut bytes: &[u8], position: &mut u64) -> io::Result<()> {
    position
        .checked_add(bytes.len() as u64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file write offset overflow"))?;
    while !bytes.is_empty() {
        match write_at(file, bytes, *position) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => {
                *position += written as u64;
                bytes = &bytes[written..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn is_append_mode(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    // SAFETY: The borrowed file keeps the descriptor open for this flag query.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags & libc::O_APPEND != 0)
}

#[cfg(windows)]
pub(crate) fn is_append_mode(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_ACCESS_INFORMATION, FileAccessInformation, NtQueryInformationFile,
    };
    use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
    use windows_sys::Win32::Storage::FileSystem::{FILE_APPEND_DATA, FILE_WRITE_DATA};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    let mut status_block = IO_STATUS_BLOCK::default();
    let mut access = FILE_ACCESS_INFORMATION::default();
    // SAFETY: The file handle is live and both output buffers are valid for the query.
    let status = unsafe {
        NtQueryInformationFile(
            file.as_raw_handle(),
            &mut status_block,
            (&mut access as *mut FILE_ACCESS_INFORMATION).cast(),
            size_of::<FILE_ACCESS_INFORMATION>() as u32,
            FileAccessInformation,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(unsafe {
            RtlNtStatusToDosError(status) as i32
        }));
    }
    // Windows forces writes to EOF when append access is granted without write access.
    Ok(access.AccessFlags & FILE_APPEND_DATA != 0 && access.AccessFlags & FILE_WRITE_DATA == 0)
}

pub(crate) fn boot_sector(layout: Fat32Layout, hidden_sectors: u32) -> [u8; 512] {
    let mut boot = [0; 512];
    boot[..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
    boot[3..11].copy_from_slice(b"MSWIN4.1");
    boot[11..13].copy_from_slice(&(SECTOR_SIZE as u16).to_le_bytes());
    boot[13] = layout.sectors_per_cluster;
    boot[14..16].copy_from_slice(&layout.reserved_sectors.to_le_bytes());
    boot[16] = layout.fat_count;
    boot[21] = 0xf8;
    boot[24..26].copy_from_slice(&63u16.to_le_bytes());
    boot[26..28].copy_from_slice(&255u16.to_le_bytes());
    boot[28..32].copy_from_slice(&hidden_sectors.to_le_bytes());
    boot[32..36].copy_from_slice(&layout.total_sectors.to_le_bytes());
    boot[36..40].copy_from_slice(&layout.sectors_per_fat.to_le_bytes());
    boot[44..48].copy_from_slice(&2u32.to_le_bytes());
    boot[48..50].copy_from_slice(&1u16.to_le_bytes());
    boot[50..52].copy_from_slice(&6u16.to_le_bytes());
    boot[64] = 0x80;
    boot[66] = 0x29;
    boot[71..82].copy_from_slice(b"NO NAME    ");
    boot[82..90].copy_from_slice(b"FAT32   ");
    // Stop execution if booted before any bootloader is installed.
    boot[90..92].copy_from_slice(&[0xeb, 0xfe]);
    boot[510..].copy_from_slice(&[0x55, 0xaa]);
    boot
}
