//! Decode documented winioctl.h byte layouts, not Rust references to
//! potentially unaligned, truncated or variable-length driver responses.

use super::{Layout, invalid, io};

fn field<const N: usize>(bytes: &[u8], start: usize) -> io::Result<[u8; N]> {
    bytes
        .get(start..)
        .and_then(|tail| tail.first_chunk())
        .copied()
        .ok_or_else(|| invalid("short Windows storage response"))
}

pub(super) fn dword(bytes: &[u8], start: usize) -> io::Result<u32> {
    Ok(u32::from_le_bytes(field(bytes, start)?))
}

fn offset(bytes: &[u8], start: usize) -> io::Result<u64> {
    i64::from_le_bytes(field(bytes, start)?)
        .try_into()
        .map_err(|_| invalid("negative Windows disk offset or length"))
}

fn bounded(bytes: &[u8], minimum: usize) -> io::Result<&[u8]> {
    let size = dword(bytes, 4)? as usize;
    let version = dword(bytes, 0)? as usize;
    if version < minimum || size < version || size > bytes.len() {
        return Err(invalid("invalid Windows descriptor size"));
    }
    Ok(&bytes[..size])
}

fn descriptor_string(descriptor: &[u8], field: usize) -> io::Result<String> {
    let index = dword(descriptor, field)? as usize;
    if index == 0 {
        return Ok(String::new());
    }
    let text = descriptor
        .get(index..)
        .filter(|_| index >= 36)
        .and_then(|s| std::ffi::CStr::from_bytes_until_nul(s).ok())
        .map(|s| s.to_bytes())
        .filter(|s| s.iter().all(|b| b.is_ascii_graphic() || *b == b' '))
        .ok_or_else(|| invalid("invalid Windows hardware identity string"))?;
    Ok(String::from_utf8_lossy(text).trim().to_owned())
}

pub(super) struct Descriptor {
    pub(super) serial: String,
    pub(super) label: String,
    pub(super) usb: bool,
    pub(super) removable: bool,
}

pub(super) fn descriptor(bytes: &[u8]) -> io::Result<Descriptor> {
    // STORAGE_DEVICE_DESCRIPTOR: BusTypeUsb = 7. A USB controller alone
    // does not prove that the media is removable.
    let bytes = bounded(bytes, 36)?;
    Ok(Descriptor {
        serial: descriptor_string(bytes, 24)?,
        label: descriptor_string(bytes, 16)?,
        usb: dword(bytes, 28)? == 7,
        removable: bytes[10] == 1,
    })
}

pub(super) fn geometry(disk: &[u8], alignment: &[u8]) -> io::Result<(u64, u32, u32, bool)> {
    // DISK_GEOMETRY_EX and STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR.
    let alignment = bounded(alignment, 28)?;
    let logical = dword(alignment, 16)?;
    if dword(disk, 20)? != logical || dword(alignment, 24)? != 0 {
        return Err(invalid("inconsistent or offset Windows disk sectors"));
    }
    Ok((
        offset(disk, 24)?,
        logical,
        dword(alignment, 20)?,
        dword(disk, 8)? == 11, // RemovableMedia
    ))
}

pub(super) fn extents(bytes: &[u8]) -> io::Result<Vec<(u32, u64, u64)>> {
    // VOLUME_DISK_EXTENTS: DWORD count, padding, DISK_EXTENT[count].
    let count = dword(bytes, 0)? as usize;
    let tail = bytes
        .get(8..)
        .filter(|s| count != 0 && s.len() / 24 >= count)
        .ok_or_else(|| invalid("incomplete Windows volume extent map"))?;
    tail.chunks_exact(24)
        .take(count)
        .map(|e| Ok((dword(e, 0)?, offset(e, 8)?, offset(e, 16)?)))
        .collect()
}

pub(super) fn layout(bytes: &[u8], capacity: u64) -> io::Result<Layout> {
    // DRIVE_LAYOUT_INFORMATION_EX: count includes unused MBR slots.
    // PARTITION_INFORMATION_EX has a 32-byte prefix and 112-byte union.
    let style = dword(bytes, 0)?;
    let count = dword(bytes, 4)? as usize;
    let tail = bytes
        .get(48..)
        .filter(|s| s.len() / 144 >= count)
        .ok_or_else(|| invalid("incomplete Windows partition layout"))?;
    let mut identity = [0; 16];
    match style {
        0 => identity[..8].copy_from_slice(&bytes[8..16]),
        1 => identity.copy_from_slice(&bytes[8..24]),
        2 if count == 0 => (),
        _ => return Err(invalid("unknown Windows partition style")),
    }
    let mut partitions = Vec::new();
    let mut protected = false;
    for entry in tail.chunks_exact(144).take(count) {
        let start = offset(entry, 8)?;
        let length = offset(entry, 16)?;
        if style == 0 && entry[32] == 0 && length == 0 {
            continue;
        }
        if dword(entry, 0)? != style
            || length == 0
            || start.checked_add(length).is_none_or(|end| end > capacity)
        {
            return Err(invalid("invalid Windows partition bounds or style"));
        }
        // Conservative allowlist. Reject EFI, MSR, recovery, dynamic,
        // service, active, hidden and any unrecognised partition.
        const BASIC_DATA: [u8; 16] = [
            0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26,
            0x99, 0xc7,
        ];
        protected |= entry[29] != 0
            || if style == 0 {
                entry[33] != 0 || !matches!(entry[32], 1 | 4 | 6 | 7 | 11 | 12 | 14)
            } else {
                entry[32..48] != BASIC_DATA || entry[64..72] != [0; 8]
            };
        partitions.push((start, length));
    }
    partitions.sort_unstable();
    Ok(Layout {
        protected,
        identity,
        partitions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w1_native_descriptor_offsets_geometry_and_bus_are_checked() {
        let mut data = [0; 64];
        data[0] = 40;
        data[4] = 64;
        data[10] = 1;
        data[16] = 40;
        data[24] = 48;
        data[28] = 7;
        data[40..45].copy_from_slice(b"USB A");
        data[48..51].copy_from_slice(b"ABC");
        let desc = descriptor(&data).unwrap();
        assert!(desc.usb && desc.removable);
        assert_eq!(desc.label, "USB A");
        assert_eq!(desc.serial, "ABC");
        data[28] = 0;
        assert!(!descriptor(&data).unwrap().usb);
        data[24] = 64;
        assert!(descriptor(&data).is_err());

        let mut disk = [0; 32];
        disk[8] = 11;
        disk[21] = 2;
        disk[25] = 16;
        let mut alignment = [0; 28];
        alignment[0] = 28;
        alignment[4] = 28;
        alignment[17] = 2;
        alignment[21] = 16;
        assert_eq!(
            geometry(&disk, &alignment).unwrap(),
            (4096, 512, 4096, true)
        );
        alignment[24] = 1;
        assert!(geometry(&disk, &alignment).is_err());
    }

    #[test]
    fn w1_native_truncated_extents_and_protected_layouts() {
        let mut data = [0; 32];
        data[0] = 1;
        data[8] = 7;
        data[25] = 16;
        assert_eq!(extents(&data).unwrap(), [(7, 0, 4096)]);
        data[0] = 2;
        assert!(extents(&data).is_err());
        data[0] = 1;
        data[31] = 0xff;
        assert!(extents(&data).is_err());

        let mut layout_bytes = [0; 192];
        layout_bytes[4] = 1;
        layout_bytes[48 + 17] = 16;
        layout_bytes[48 + 32] = 7;
        assert!(!layout(&layout_bytes, 4096).unwrap().protected);
        layout_bytes[48 + 33] = 1;
        assert!(layout(&layout_bytes, 4096).unwrap().protected);
        layout_bytes[48 + 33] = 0;
        layout_bytes[48 + 32] = 0x27;
        assert!(layout(&layout_bytes, 4096).unwrap().protected);
        assert!(layout(&layout_bytes[..191], 4096).is_err());
    }
}
