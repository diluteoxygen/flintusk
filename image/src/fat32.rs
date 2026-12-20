use std::fs::File;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;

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

/// Format a sector-aligned partition within an existing regular file.
/// Offsets and capacity are in bytes. Only filesystem metadata and the root
/// cluster are initialized. Invalid geometry is rejected before any writes.
/// The caller must ensure exclusive access to the file contents and length and
/// prevent changes to handle access flags throughout formatting. Positional writes
/// tolerate concurrent cursor movement through cloned handles, but on Windows may
/// also change the shared cursor.
pub fn format_fat32(file: &mut File, offset: u64, capacity: u64) -> io::Result<Fat32Layout> {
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
            "cannot format with an append-mode file handle",
        ));
    }

    let boot = boot_sector(layout, hidden_sectors);
    let mut info = [0; 512];
    info[..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    info[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    info[488..492].copy_from_slice(&(layout.cluster_count - 1).to_le_bytes());
    info[492..496].copy_from_slice(&3u32.to_le_bytes());
    info[508..].copy_from_slice(&0xaa55_0000u32.to_le_bytes());

    let mut reserved = [0; RESERVED_SECTORS as usize * 512];
    for start in [0, 6 * 512] {
        reserved[start..start + 512].copy_from_slice(&boot);
        reserved[start + 512..start + 1024].copy_from_slice(&info);
    }
    let mut position = offset;
    write_all_at(file, &reserved, &mut position)?;

    let mut first_fat_sector = [0; 512];
    first_fat_sector[..4].copy_from_slice(&0x0fff_fff8u32.to_le_bytes());
    first_fat_sector[4..8].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
    first_fat_sector[8..12].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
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
fn is_append_mode(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    // SAFETY: The borrowed file keeps the descriptor open for this flag query.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags & libc::O_APPEND != 0)
}

#[cfg(windows)]
fn is_append_mode(file: &File) -> io::Result<bool> {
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

fn boot_sector(layout: Fat32Layout, hidden_sectors: u32) -> [u8; 512] {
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
