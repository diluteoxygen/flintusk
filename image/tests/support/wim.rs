// Synthetic resource layout, not a captured Windows image.
pub fn wim(records: &[(u8, usize)]) -> Vec<u8> {
    let mut bytes = vec![0; 208];
    bytes[..8].copy_from_slice(b"MSWIM\0\0\0");
    bytes[8..12].copy_from_slice(&208u32.to_le_bytes());
    bytes[12..16].copy_from_slice(&0x10d00u32.to_le_bytes());
    if records.iter().any(|&(flags, _)| flags & 4 != 0) {
        bytes[16..20].copy_from_slice(&0x40082u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&32768u32.to_le_bytes());
    }
    bytes[24..40].fill(0x37);
    bytes[40..44].copy_from_slice(&[1, 0, 1, 0]);
    let images = records.iter().filter(|&&(flags, _)| flags & 2 != 0).count();
    bytes[44..48].copy_from_slice(&(images as u32).to_le_bytes());
    let mut table = Vec::new();
    for (i, &(flags, size)) in records.iter().enumerate() {
        let original = if flags & 4 == 0 { size } else { size * 2 };
        table.extend_from_slice(&(size as u64).to_le_bytes()[..7]);
        table.push(flags);
        table.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        table.extend_from_slice(&(original as u64).to_le_bytes());
        table.extend_from_slice(&1u16.to_le_bytes());
        table.extend_from_slice(&(3 + i as u32).to_le_bytes());
        table.extend_from_slice(&[0x21 + i as u8; 20]);
        bytes.resize(bytes.len() + size, 0x61 + i as u8);
    }
    let xml = bytes.len() as u64;
    bytes.extend_from_slice(b"xml-data");
    bytes[72] = 8;
    bytes[79] = 2;
    bytes[80..88].copy_from_slice(&xml.to_le_bytes());
    bytes[88] = 8;
    if !table.is_empty() {
        let offset = bytes.len() as u64;
        let len = (table.len() as u64).to_le_bytes();
        bytes[48..56].copy_from_slice(&len);
        bytes[55] = 2;
        bytes[56..64].copy_from_slice(&offset.to_le_bytes());
        bytes[64..72].copy_from_slice(&len);
        bytes.extend_from_slice(&table);
    }
    bytes
}
