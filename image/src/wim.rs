use crate::invalid;
use std::io::{self, Read, Seek, SeekFrom};

const HEADER_SIZE: usize = 208;
const RESOURCE_SIZE_MASK: u64 = (1 << 56) - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WimResource {
    pub flags: u8,
    pub stored_size: u64,
    pub offset: u64,
    pub original_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WimHeader {
    pub version: u32,
    pub flags: u32,
    pub chunk_size: u32,
    pub guid: [u8; 16],
    pub part_number: u16,
    pub total_parts: u16,
    pub image_count: u32,
    pub lookup_table: WimResource,
    pub xml: WimResource,
    pub boot_metadata: WimResource,
    pub boot_index: u32,
    pub integrity: WimResource,
}

/// Read a standard 208-byte WIM header from the start of a logical WIM stream.
/// Validate the part numbers, boot index and stored ranges of all four header
/// resources against the stream length. Resource contents are not read.
/// Restores the original stream position on success or error.
pub fn read_wim_header<R: Read + Seek>(source: &mut R) -> io::Result<WimHeader> {
    let position = source.stream_position()?;
    let result = parse_header(source);
    source.seek(SeekFrom::Start(position))?;
    result
}

fn parse_header<R: Read + Seek>(source: &mut R) -> io::Result<WimHeader> {
    let size = source.seek(SeekFrom::End(0))?;
    if size < HEADER_SIZE as u64 {
        return Err(invalid("truncated WIM header"));
    }
    source.seek(SeekFrom::Start(0))?;
    let mut bytes = [0; HEADER_SIZE];
    source.read_exact(&mut bytes)?;
    if &bytes[..8] != b"MSWIM\0\0\0" {
        return Err(invalid("invalid WIM signature"));
    }
    let u32_at = |at| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    if u32_at(8) != HEADER_SIZE as u32 {
        return Err(invalid("unsupported WIM header size"));
    }
    let part_number = u16::from_le_bytes(bytes[40..42].try_into().unwrap());
    let total_parts = u16::from_le_bytes(bytes[42..44].try_into().unwrap());
    if part_number == 0 || part_number > total_parts {
        return Err(invalid("invalid WIM part number"));
    }
    let image_count = u32_at(44);
    let boot_index = u32_at(120);
    if boot_index > image_count {
        return Err(invalid("invalid WIM boot index"));
    }
    Ok(WimHeader {
        version: u32_at(12),
        flags: u32_at(16),
        chunk_size: u32_at(20),
        guid: bytes[24..40].try_into().unwrap(),
        part_number,
        total_parts,
        image_count,
        lookup_table: parse_resource(&bytes[48..72], size)?,
        xml: parse_resource(&bytes[72..96], size)?,
        boot_metadata: parse_resource(&bytes[96..120], size)?,
        boot_index,
        integrity: parse_resource(&bytes[124..148], size)?,
    })
}

fn parse_resource(bytes: &[u8], size: u64) -> io::Result<WimResource> {
    let packed_size = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let stored_size = packed_size & RESOURCE_SIZE_MASK;
    let offset = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    let original_size = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    let end = offset
        .checked_add(stored_size)
        .ok_or_else(|| invalid("WIM resource range overflows"))?;
    if end > size || (stored_size != 0 && offset < HEADER_SIZE as u64) {
        return Err(invalid("WIM resource outside data area"));
    }
    Ok(WimResource {
        flags: (packed_size >> 56) as u8,
        stored_size,
        offset,
        original_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    fn header() -> [u8; 208] {
        let mut bytes = [0; 208];
        bytes[..8].copy_from_slice(b"MSWIM\0\0\0");
        bytes[8..12].copy_from_slice(&208u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&0x10d00u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&0x0004_0002u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&32768u32.to_le_bytes());
        bytes[24..40].copy_from_slice(&[0x42; 16]);
        bytes[40..42].copy_from_slice(&1u16.to_le_bytes());
        bytes[42..44].copy_from_slice(&1u16.to_le_bytes());
        bytes[44..48].copy_from_slice(&2u32.to_le_bytes());
        resource(&mut bytes, 48, 0x02, 16, 208, 16);
        resource(&mut bytes, 72, 0x04, 8, 224, 32);
        resource(&mut bytes, 96, 0x02, 12, 232, 12);
        bytes[120..124].copy_from_slice(&2u32.to_le_bytes());
        resource(&mut bytes, 124, 0, 12, 244, 12);
        bytes
    }

    fn resource(bytes: &mut [u8], at: usize, flags: u8, size: u64, offset: u64, original: u64) {
        bytes[at..at + 8].copy_from_slice(&(size | (u64::from(flags) << 56)).to_le_bytes());
        bytes[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
        bytes[at + 16..at + 24].copy_from_slice(&original.to_le_bytes());
    }

    fn fixture(bytes: &[u8], len: u64) -> std::fs::File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file.set_len(len).unwrap();
        file.seek(SeekFrom::Start(17)).unwrap();
        file
    }

    fn reject(bytes: &[u8], len: u64) {
        let mut file = fixture(bytes, len);
        assert_eq!(
            read_wim_header(&mut file).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn reads_header_and_restores_position() {
        let mut file = fixture(&header(), 256);
        let parsed = read_wim_header(&mut file).unwrap();
        assert_eq!(parsed.version, 0x10d00);
        assert_eq!(parsed.flags, 0x0004_0002);
        assert_eq!(parsed.chunk_size, 32768);
        assert_eq!(parsed.guid, [0x42; 16]);
        assert_eq!(
            (
                parsed.part_number,
                parsed.total_parts,
                parsed.image_count,
                parsed.boot_index
            ),
            (1, 1, 2, 2)
        );
        assert_eq!(
            parsed.lookup_table,
            WimResource {
                flags: 2,
                stored_size: 16,
                offset: 208,
                original_size: 16
            }
        );
        assert_eq!(
            parsed.xml,
            WimResource {
                flags: 4,
                stored_size: 8,
                offset: 224,
                original_size: 32
            }
        );
        assert_eq!(parsed.boot_metadata.offset, 232);
        assert_eq!(parsed.integrity.offset, 244);
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn rejects_truncated_and_invalid_headers() {
        let bytes = header();
        for len in [0, 7, 47, 147, 207] {
            reject(&bytes[..len], len as u64);
        }
        let mut bytes = header();
        bytes[0] = b'X';
        reject(&bytes, 256);
        for size in [147u32, 209, u32::MAX] {
            let mut bytes = header();
            bytes[8..12].copy_from_slice(&size.to_le_bytes());
            reject(&bytes, 256);
        }
        let mut bytes = header();
        bytes[40..42].copy_from_slice(&2u16.to_le_bytes());
        reject(&bytes, 256);
        let mut bytes = header();
        bytes[120..124].copy_from_slice(&3u32.to_le_bytes());
        reject(&bytes, 256);
    }

    #[test]
    fn rejects_overflowing_and_out_of_bounds_resources() {
        for at in [48, 72, 96, 124] {
            for offset in [u64::MAX - 3, 207, 249, 257] {
                let mut bytes = header();
                resource(&mut bytes, at, 4, 8, offset, 32);
                reject(&bytes, 256);
            }
        }
    }

    #[test]
    fn accepts_absent_optional_resources_and_large_offsets() {
        let mut bytes = header();
        bytes[96..148].fill(0);
        let offset = u64::from(u32::MAX) + 1;
        resource(&mut bytes, 48, 2, 16, offset, 16);
        let mut file = fixture(&bytes, offset + 16);
        let parsed = read_wim_header(&mut file).unwrap();
        assert_eq!(parsed.lookup_table.offset, offset);
        assert_eq!(parsed.boot_metadata.stored_size, 0);
        assert_eq!(parsed.integrity.stored_size, 0);
        assert_eq!(file.stream_position().unwrap(), 17);
    }
}
