use crate::invalid;
use std::io::{self, Read, Seek, SeekFrom};

const SECTOR: u64 = 2048;
const DESCRIPTORS: u64 = 16 * SECTOR;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsoLayout {
    Plain,
    Hybrid,
    NotIso,
}

/// Detect an ISO image's layout from its volume descriptors and partition metadata.
///
/// A populated protective MBR entry requires a primary GPT header and partition
/// array with valid checksums and in-image bounds. GPT validation is limited to
/// primary metadata integrity and geometry.
/// Malformed ISO or partition metadata returns an invalid-data error.
///
/// Restores the original stream position before returning, including on detection
/// errors. If restoration fails, returns the seek error.
pub fn detect_iso<R: Read + Seek>(source: &mut R) -> io::Result<IsoLayout> {
    let position = source.stream_position()?;
    let result = detect_layout(source);
    source.seek(SeekFrom::Start(position))?;
    result
}

fn detect_layout<R: Read + Seek>(source: &mut R) -> io::Result<IsoLayout> {
    let size = source.seek(SeekFrom::End(0))?;
    if size < DESCRIPTORS + 6 {
        return Ok(IsoLayout::NotIso);
    }
    source.seek(SeekFrom::Start(DESCRIPTORS))?;
    let mut header = [0; 6];
    source.read_exact(&mut header)?;
    if &header[1..] != b"CD001" {
        return Ok(IsoLayout::NotIso);
    }

    let mut offset = DESCRIPTORS;
    let mut primary = false;
    let mut descriptor = [0; SECTOR as usize];
    loop {
        if size - offset < SECTOR {
            return Err(invalid("truncated ISO volume descriptor"));
        }
        source.seek(SeekFrom::Start(offset))?;
        source.read_exact(&mut descriptor)?;
        if &descriptor[1..6] != b"CD001" || descriptor[6] != 1 {
            return Err(invalid("invalid ISO volume descriptor"));
        }
        match descriptor[0] {
            1 => primary = true,
            0 | 2 | 3 => (),
            255 if primary => break,
            _ => return Err(invalid("invalid ISO volume descriptor type")),
        }
        offset += SECTOR;
    }
    source.seek(SeekFrom::Start(0))?;
    let mut mbr = [0; 512];
    source.read_exact(&mut mbr)?;
    if mbr[510..] != [0x55, 0xaa] {
        return Ok(IsoLayout::Plain);
    }
    let mut hybrid = false;
    for entry in mbr[446..510].chunks_exact(16) {
        if entry.iter().all(|&byte| byte == 0) {
            continue;
        }
        let start = u64::from(u32::from_le_bytes(entry[8..12].try_into().unwrap()));
        let count = u64::from(u32::from_le_bytes(entry[12..16].try_into().unwrap()));
        if !matches!(entry[0], 0 | 0x80) || entry[4] == 0 || count == 0 {
            return Err(invalid("invalid MBR partition entry"));
        }
        if start + count > size / 512 {
            return Err(invalid("MBR partition exceeds image size"));
        }
        if entry[4] == 0xee {
            if start != 1 {
                return Err(invalid("invalid protective MBR partition"));
            }
            validate_gpt(source, size)?;
        }
        hybrid = true;
    }
    Ok(if hybrid {
        IsoLayout::Hybrid
    } else {
        IsoLayout::Plain
    })
}

fn validate_gpt<R: Read + Seek>(source: &mut R, size: u64) -> io::Result<()> {
    let sectors = size / 512;
    source.seek(SeekFrom::Start(512))?;
    let mut header = [0; 512];
    source.read_exact(&mut header)?;
    let field32 = |offset| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
    let field64 = |offset| u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap());
    let header_size = field32(12) as usize;
    if &header[..8] != b"EFI PART"
        || field32(8) != 0x0001_0000
        || !(92..=512).contains(&header_size)
        || field32(20) != 0
        || field64(24) != 1
    {
        return Err(invalid("invalid GPT header"));
    }
    let backup = field64(32);
    let first = field64(40);
    let last = field64(48);
    let table = field64(72);
    let count = field32(80);
    let entry_size = field32(84);
    let table_crc = field32(88);
    let header_crc = field32(16);
    header[16..20].fill(0);
    if crc32fast::hash(&header[..header_size]) != header_crc {
        return Err(invalid("invalid GPT header checksum"));
    }

    let table_bytes = u64::from(count) * u64::from(entry_size);
    let table_sectors = table_bytes.div_ceil(512);
    if count == 0
        || entry_size < 128
        || !entry_size.is_power_of_two()
        || table < 2
        || table
            .checked_add(table_sectors)
            .is_none_or(|end| end > first)
        || first > last
        || last >= backup
        || backup >= sectors
        || backup - last <= table_sectors
    {
        return Err(invalid("invalid GPT partition array bounds"));
    }

    source.seek(SeekFrom::Start(table * 512))?;
    let mut remaining = table_bytes;
    let mut buffer = [0; 8192];
    let mut checksum = crc32fast::Hasher::new();
    while remaining != 0 {
        let len = remaining.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..len])?;
        checksum.update(&buffer[..len]);
        remaining -= len as u64;
    }
    if checksum.finalize() != table_crc {
        return Err(invalid("invalid GPT partition array checksum"));
    }
    Ok(())
}
