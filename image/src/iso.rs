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

pub fn detect_iso<R: Read + Seek>(source: &mut R) -> io::Result<IsoLayout> {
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
        hybrid = true;
    }
    Ok(if hybrid {
        IsoLayout::Hybrid
    } else {
        IsoLayout::Plain
    })
}
