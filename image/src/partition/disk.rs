use super::{GPT_ARRAY_SECTORS, SECTOR_SIZE, START_LBA, build_gpt, build_mbr};
use crate::fat32::{
    Fat32DataWriter, boot_sector, fat32_layout, fsinfo_sector, validate_allocation_maps,
};
use crate::invalid;
use crate::transfer::with_position;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum DiskFormat {
    Volume,
    Mbr,
    Gpt {
        disk_guid: [u8; 16],
        partition_guid: [u8; 16],
    },
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct DiskLayout {
    pub format: DiskFormat,
    pub size_bytes: u64,
    pub partition_offset: u64,
    pub partition_bytes: u64,
}

impl DiskLayout {
    pub(crate) fn new(size_bytes: u64, format: DiskFormat) -> io::Result<Self> {
        let start = u64::from(START_LBA) * SECTOR_SIZE;
        let (partition_offset, reserved_end) = match format {
            DiskFormat::Volume => (0, 0),
            DiskFormat::Mbr => {
                build_mbr(size_bytes)?;
                (start, 0)
            }
            DiskFormat::Gpt {
                disk_guid,
                partition_guid,
            } => {
                if disk_guid == partition_guid || [disk_guid, partition_guid].contains(&[0xff; 16])
                {
                    return Err(invalid("expected distinct, non-reserved GPT IDs"));
                }
                build_gpt(size_bytes, disk_guid, partition_guid)?;
                (start, (GPT_ARRAY_SECTORS + 1) * SECTOR_SIZE)
            }
        };
        let partition_bytes = size_bytes
            .checked_sub(partition_offset + reserved_end)
            .ok_or_else(|| invalid("image is too small for partition metadata"))?;
        fat32_layout(partition_bytes)?;
        Ok(Self {
            format,
            size_bytes,
            partition_offset,
            partition_bytes,
        })
    }

    fn metadata(&self, mut visit: impl FnMut(u64, &[u8]) -> io::Result<()>) -> io::Result<()> {
        match self.format {
            DiskFormat::Volume => Ok(()),
            DiskFormat::Mbr => visit(0, &build_mbr(self.size_bytes)?),
            DiskFormat::Gpt {
                disk_guid,
                partition_guid,
            } => {
                let layout = build_gpt(self.size_bytes, disk_guid, partition_guid)?;
                visit(0, &layout.protective_mbr)?;
                visit(SECTOR_SIZE, &layout.primary_header)?;
                visit(2 * SECTOR_SIZE, &layout.partition_array)?;
                visit(
                    layout.backup_array_lba * SECTOR_SIZE,
                    &layout.partition_array,
                )?;
                visit(self.size_bytes - SECTOR_SIZE, &layout.backup_header)
            }
        }
    }

    pub(crate) fn initialize(&self, file: &mut File) -> io::Result<()> {
        file.set_len(self.size_bytes)?;
        self.metadata(|at, bytes| {
            Fat32DataWriter::new(file, at, bytes.len() as u64)?.write_all(bytes)
        })?;
        crate::format_fat32(file, self.partition_offset, self.partition_bytes)?;
        Ok(())
    }
}

/// Read-only recognition of Flintusk's canonical whole-disk or volume
/// layouts. Checks both GPT copies, boot sectors, FSInfo and allocation
/// maps, but does not traverse directories or verify file data.
/// Does not accept arbitrary third-party partition schemes.
pub fn inspect_media_image<R: Read + Seek>(source: &mut R) -> io::Result<DiskLayout> {
    with_position(source, |source| {
        let length = source.seek(SeekFrom::End(0))?;
        let mut sector = [0; 512];
        source.rewind()?;
        source.read_exact(&mut sector)?;
        let format = match sector[450] {
            0x0c => DiskFormat::Mbr,
            0xee => {
                let mut disk_guid = [0; 16];
                let mut partition_guid = [0; 16];
                source.seek(SeekFrom::Start(SECTOR_SIZE + 56))?;
                source.read_exact(&mut disk_guid)?;
                source.seek(SeekFrom::Start(2 * SECTOR_SIZE + 16))?;
                source.read_exact(&mut partition_guid)?;
                DiskFormat::Gpt {
                    disk_guid,
                    partition_guid,
                }
            }
            0 if &sector[82..90] == b"FAT32   " => DiskFormat::Volume,
            _ => return Err(invalid("unknown disk image layout")),
        };
        let layout = DiskLayout::new(length, format)?;
        layout.metadata(|at, expected| {
            source.seek(SeekFrom::Start(at))?;
            let mut actual = vec![0; expected.len()];
            source.read_exact(&mut actual)?;
            if actual != expected {
                return Err(invalid("partition metadata or backup mismatch"));
            }
            Ok(())
        })?;
        let fat = fat32_layout(layout.partition_bytes)?;
        let boot = boot_sector(fat, (layout.partition_offset / SECTOR_SIZE) as u32);
        let mut free = None;
        for relative in [0, 6] {
            source.seek(SeekFrom::Start(
                layout.partition_offset + relative * SECTOR_SIZE,
            ))?;
            source.read_exact(&mut sector)?;
            if sector != boot {
                return Err(invalid("unexpected FAT32 boot sector"));
            }
            source.read_exact(&mut sector)?;
            let count = u32::from_le_bytes(sector[488..492].try_into().unwrap());
            if count >= fat.cluster_count || free.is_some_and(|n| n != count) {
                return Err(invalid("inconsistent FAT32 free cluster count"));
            }
            let next = if count == 0 {
                u32::MAX
            } else {
                fat.cluster_count + 2 - count
            };
            if sector != fsinfo_sector(count, next) {
                return Err(invalid("invalid FAT32 FSInfo"));
            }
            free = Some(count);
        }
        let start = layout.partition_offset + u64::from(fat.reserved_sectors) * SECTOR_SIZE;
        let end = fat.cluster_count + 2 - free.ok_or_else(|| invalid("missing FAT32 FSInfo"))?;
        validate_allocation_maps(start, fat, end, true, |bytes, at| {
            source.seek(SeekFrom::Start(at))?;
            source.read_exact(bytes)
        })?;
        Ok(layout)
    })
}
