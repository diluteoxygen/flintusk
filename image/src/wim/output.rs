use super::{
    EMPTY_RESOURCE, HEADER_FLAG_SPANNED, HEADER_SIZE, RESOURCE_COMPRESSED, RESOURCE_METADATA,
    RESOURCE_SIZE_MASK, WimHeader, WimResource, WimSplitPart, lookup_record_count, plan_split,
    read_wim_header, validate_resource_range,
};
use crate::invalid;
use crate::transfer::{MediaObserver, Transfer, planning, with_position};
use std::io::{self, Read, Seek, SeekFrom, Write};

mod directory;
pub use directory::WimDirectory;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WimFile {
    pub name: String,
    pub part_number: u16,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WimManifest {
    pub parts: Vec<WimFile>,
    pub total_bytes: u64,
}

/// A single fresh transaction. `stage` owns any artifacts it creates, even
/// on error. Writers are flushed before `finish` and dropped on failure.
/// `publish` must not overwrite unrelated files. On any error after the
/// first stage attempt, `abandon` must also undo partial publication.
pub trait WimSink {
    type Writer: Write;

    fn stage(&mut self, file: &WimFile) -> io::Result<Self::Writer>;
    fn finish(&mut self, file: &WimFile, writer: Self::Writer) -> io::Result<()>;
    /// Seekable sinks can compare staged metadata to the outgoing bytes.
    fn finish_serialized(
        &mut self,
        file: &WimFile,
        writer: Self::Writer,
        _expected: ([u8; HEADER_SIZE], u32),
    ) -> io::Result<()> {
        self.finish(file, writer)
    }
    fn publish(&mut self) -> io::Result<()>;
    fn abandon(&mut self) -> io::Result<()>;

    fn publish_checked(&mut self, observer: &dyn MediaObserver) -> io::Result<()> {
        observer.check()?;
        self.publish()
    }
}

/// The exact output of `write_wim_split`, without opening a destination.
/// Checks compressed chunk boundaries (including XML) in bounded memory
/// without decoding payloads. Absent header resources must be all zero.
pub fn plan_wim_output<R: Read + Seek>(
    source: &mut R,
    limit: u64,
    guid: [u8; 16],
) -> io::Result<WimManifest> {
    with_position(source, |source| {
        Ok(PreparedSplit::new(source, limit, guid)?.manifest)
    })
}

/// Split a stable, standalone WIM 1.13 starting at logical offset zero.
/// `guid` is the exact 16 on-disk bytes (not a UUID string); nil and all-ones
/// IDs are reserved. Supply a fresh ID for each set. Even one part is named
/// `install.swm`. Before staging, validates source integrity structure and
/// chunk offsets as in [`plan_wim_output`]. Payloads are not decoded, hashes
/// are not verified, and no integrity table is emitted.
///
/// The caller retains both objects. The original position is restored before
/// publication, including on staging errors. A failed restore fails the set.
/// Only failed cleanup can leave owned staging after a returned error.
pub fn write_wim_split<R: Read + Seek, S: WimSink>(
    source: &mut R,
    limit: u64,
    guid: [u8; 16],
    sink: &mut S,
    observer: &mut dyn MediaObserver,
) -> io::Result<WimManifest> {
    planning(observer)?;
    let plan = with_position(source, |source| PreparedSplit::new(source, limit, guid))?;
    let mut transfer = Transfer::new(observer, plan.manifest.total_bytes)?;
    let mut started = false;
    let staged = with_position(source, |source| {
        for (index, file) in plan.manifest.parts.iter().enumerate() {
            transfer.observer.check()?;
            started = true;
            let mut writer = sink.stage(file)?;
            let metadata = plan.write_part(index, source, &mut writer, &mut transfer)?;
            transfer.observer.check()?;
            sink.finish_serialized(file, writer, metadata)?;
        }
        Ok(())
    });
    let result = staged
        .and_then(|()| transfer.finalize())
        .and_then(|()| sink.publish_checked(transfer.observer));
    if let Err(error) = result {
        if started && let Err(cleanup) = sink.abandon() {
            return Err(io::Error::other(format!(
                "{error}; WIM staging cleanup failed; output state uncertain: {cleanup}"
            )));
        }
        return Err(error);
    }
    transfer.published();
    Ok(plan.manifest)
}

// Only constructed here, from the canonical planner, never from caller placements.
pub(crate) struct PreparedSplit {
    header: WimHeader,
    parts: Vec<WimSplitPart>,
    // Reference counts and digests are not part of the placement descriptor.
    lookup_tails: Vec<[u8; 24]>,
    pub(crate) manifest: WimManifest,
}

impl PreparedSplit {
    pub(crate) fn new<R: Read + Seek>(
        source: &mut R,
        limit: u64,
        guid: [u8; 16],
    ) -> io::Result<Self> {
        if guid == [0; 16] || guid == [0xff; 16] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "reserved split GUID",
            ));
        }
        let mut header = read_wim_header(source)?;
        source.seek(SeekFrom::Start(148))?;
        let mut reserved = [0; HEADER_SIZE - 148];
        source.read_exact(&mut reserved)?;
        if reserved != [0; HEADER_SIZE - 148] {
            return Err(invalid("nonzero reserved WIM header bytes"));
        }
        validate_settings(&header)?;
        let length = source.seek(SeekFrom::End(0))?;
        let mut lookup_tails = Vec::new();
        let parts = plan_split(source, limit, false, |tail| lookup_tails.push(tail))?;
        header.guid = guid;
        let manifest = validate(&header, &parts, &lookup_tails, length, limit)?;
        validate_chunk_tables(source, &header, &parts)?;
        Ok(Self {
            header,
            parts,
            lookup_tails,
            manifest,
        })
    }

    pub(crate) fn write_part<R: Read + Seek>(
        &self,
        index: usize,
        source: &mut R,
        writer: &mut impl Write,
        transfer: &mut Transfer<'_>,
    ) -> io::Result<([u8; HEADER_SIZE], u32)> {
        let part = self
            .parts
            .get(index)
            .ok_or_else(|| invalid("no such WIM part"))?;
        let start = transfer.bytes;
        let boundary = |accepted: u64, expected: u64| {
            if accepted.checked_sub(start) != Some(expected) {
                return Err(invalid("WIM section did not end at planned offset"));
            }
            Ok(())
        };
        let header = encode_header(&self.header, part)?;
        transfer.send(writer, &header)?;
        boundary(transfer.bytes, HEADER_SIZE as u64)?;
        part.visit_resource_bytes(source, |_, data| transfer.send(writer, data))?;
        let lookup = part.lookup_table;
        let at = if lookup == EMPTY_RESOURCE {
            HEADER_SIZE as u64
        } else {
            lookup.offset
        };
        boundary(transfer.bytes, at)?;
        let mut lookup_crc = crc32fast::Hasher::new();
        part.visit_lookup_records(source, |placement, record| {
            if record[26..] != self.lookup_tails[placement.lookup_index as usize] {
                return Err(invalid(
                    "WIM lookup references or digest changed during split",
                ));
            }
            let mut bytes = *record;
            let relocated = WimResource {
                offset: placement.destination_offset,
                ..placement.resource
            };
            descriptor(&mut bytes[..24], relocated)?;
            bytes[24..26].copy_from_slice(&part.part_number.to_le_bytes());
            lookup_crc.update(&bytes);
            transfer.send(writer, &bytes)
        })?;
        boundary(transfer.bytes, at + lookup.stored_size)?;
        part.visit_xml_bytes(source, |data| transfer.send(writer, data))?;
        boundary(transfer.bytes, part.size_bytes)?;
        transfer.flush(writer)?;
        Ok((header, lookup_crc.finalize()))
    }
}

fn validate_settings(header: &WimHeader) -> io::Result<()> {
    const COMPRESSED: u32 = 2;
    const READ_ONLY: u32 = 4;
    const REPARSE_FIX: u32 = 0x80;
    const XPRESS: u32 = 0x20000;
    const LZX: u32 = 0x40000;
    let flags = header.flags & !(READ_ONLY | REPARSE_FIX);
    let chunk = header.chunk_size;
    let valid = match flags {
        0 => chunk == 0,
        f if f == COMPRESSED | XPRESS => (4096..=65536).contains(&chunk) && chunk.is_power_of_two(),
        f if f == COMPRESSED | LZX => (32768..=2097152).contains(&chunk) && chunk.is_power_of_two(),
        _ => false,
    };
    if !valid {
        return Err(invalid(
            "unsupported WIM header flags or compression chunk size",
        ));
    }
    for resource in [
        header.lookup_table,
        header.xml,
        header.boot_metadata,
        header.integrity,
    ] {
        if resource.stored_size == 0 && resource != EMPTY_RESOURCE {
            return Err(invalid(
                "nonempty descriptor for absent WIM header resource",
            ));
        }
    }
    Ok(())
}

fn validate_storage(resource: WimResource, chunk: u32) -> io::Result<()> {
    if resource.flags & !(RESOURCE_METADATA | RESOURCE_COMPRESSED) != 0
        || resource.stored_size > RESOURCE_SIZE_MASK
        || (resource.stored_size == 0) != (resource.original_size == 0)
    {
        return Err(invalid("unsupported WIM storage descriptor"));
    }
    if resource.flags & RESOURCE_COMPRESSED == 0 {
        if resource.stored_size != resource.original_size {
            return Err(invalid("inconsistent uncompressed WIM lengths"));
        }
    } else if chunk == 0 || resource.stored_size == 0 {
        return Err(invalid("compressed WIM resource without data or codec"));
    }
    Ok(())
}

// Check tables only after descriptor, range and overlap validation. Boot
// metadata aliases a lookup record; XML is shared by all output parts.
fn validate_chunk_tables<R: Read + Seek>(
    source: &mut R,
    header: &WimHeader,
    parts: &[WimSplitPart],
) -> io::Result<()> {
    let chunk = u64::from(header.chunk_size);
    let mut buffer = [0u8; 8192];
    let records = parts
        .iter()
        .flat_map(|part| &part.resources)
        .map(|p| p.resource);
    for resource in std::iter::once(header.xml).chain(records) {
        if resource.flags & RESOURCE_COMPRESSED == 0 {
            continue;
        }
        let chunks = resource.original_size.div_ceil(chunk);
        let width = if resource.original_size > u64::from(u32::MAX) {
            8
        } else {
            4
        };
        let mut remaining = (chunks - 1)
            .checked_mul(width)
            .ok_or_else(|| invalid("WIM chunk table size overflows"))?;
        // Offset zero is implicit and starts immediately after the table.
        let payload = resource
            .stored_size
            .checked_sub(remaining)
            .filter(|&size| size >= chunks && size <= resource.original_size)
            .ok_or_else(|| invalid("invalid WIM chunk table or payload size"))?;
        if remaining == 0 {
            continue;
        }
        source.seek(SeekFrom::Start(resource.offset))?;
        let mut previous = 0;
        while remaining != 0 {
            let len = remaining.min(buffer.len() as u64) as usize;
            source.read_exact(&mut buffer[..len])?;
            for entry in buffer[..len].chunks_exact(width as usize) {
                let mut bytes = [0; 8];
                bytes[..entry.len()].copy_from_slice(entry);
                let end = u64::from_le_bytes(bytes);
                if end <= previous || end >= payload || end - previous > chunk {
                    return Err(invalid("invalid WIM chunk offset"));
                }
                previous = end;
            }
            remaining -= len as u64;
        }
        let last = resource.original_size - (chunks - 1) * chunk;
        if payload - previous > last {
            return Err(invalid("oversized final WIM chunk"));
        }
    }
    Ok(())
}

fn validate(
    header: &WimHeader,
    parts: &[WimSplitPart],
    lookup_tails: &[[u8; 24]],
    length: u64,
    limit: u64,
) -> io::Result<WimManifest> {
    let count = lookup_record_count(header)?;
    if count > super::MAX_SPLIT_PLACEMENTS || parts.is_empty() || parts.len() > u16::MAX as usize {
        return Err(invalid("WIM output exceeds placement or part limits"));
    }
    if lookup_tails.len() as u64 != count {
        return Err(invalid("inconsistent WIM reference counts"));
    }
    let mut seen = vec![false; count as usize];
    let mut ranges = Vec::with_capacity(seen.len() + 3);
    let mut add_range = |resource: WimResource| -> io::Result<()> {
        validate_resource_range(resource.offset, resource.stored_size, length)?;
        if resource.stored_size != 0 {
            ranges.push((resource.offset, resource.offset + resource.stored_size));
        }
        Ok(())
    };
    validate_storage(header.xml, header.chunk_size)?;
    for resource in [header.lookup_table, header.xml, header.integrity] {
        add_range(resource)?;
    }
    let mut metadata = 0;
    let mut boot = EMPTY_RESOURCE;
    let mut files = Vec::with_capacity(parts.len());
    let mut total_bytes = 0u64;
    let spanned = parts.len() > 1;
    let flags = header.flags | if spanned { HEADER_FLAG_SPANNED } else { 0 };
    for (index, part) in parts.iter().enumerate() {
        if part.part_number as usize != index + 1
            || part.total_parts as usize != parts.len()
            || part.flags != flags
            || part.size_bytes > limit
        {
            return Err(invalid("inconsistent WIM part number, flags or length"));
        }
        if part.integrity != EMPTY_RESOURCE {
            return Err(invalid("writing WIM integrity digests is not supported"));
        }
        part.validate_lookup_destination()?;
        let xml = if header.xml.stored_size == 0 {
            EMPTY_RESOURCE
        } else {
            WimResource {
                offset: part
                    .size_bytes
                    .checked_sub(header.xml.stored_size)
                    .ok_or_else(|| invalid("WIM XML exceeds part"))?,
                ..header.xml
            }
        };
        if part.xml != xml {
            return Err(invalid("inconsistent WIM XML placement"));
        }
        for placement in &part.resources {
            if placement.lookup_index >= count || seen[placement.lookup_index as usize] {
                return Err(invalid("missing or repeated WIM lookup index"));
            }
            seen[placement.lookup_index as usize] = true;
            let resource = placement.resource;
            validate_storage(resource, header.chunk_size)?;
            add_range(resource)?;
            if resource.flags & RESOURCE_METADATA != 0 {
                if index != 0 || resource.stored_size == 0 {
                    return Err(invalid("invalid WIM image metadata placement"));
                }
                // Deleted images can leave metadata in the lookup table. Preserve
                // those records without assigning them an image number.
                if lookup_tails[placement.lookup_index as usize][..4] == [0; 4] {
                    continue;
                }
                metadata += 1;
                if metadata == header.boot_index {
                    if header.boot_metadata != resource {
                        return Err(invalid("WIM boot index does not identify boot metadata"));
                    }
                    boot = WimResource {
                        offset: placement.destination_offset,
                        ..resource
                    };
                }
            }
        }
        if part.boot_metadata != (if spanned { EMPTY_RESOURCE } else { boot })
            || part.boot_index != (if spanned { 0 } else { header.boot_index })
        {
            return Err(invalid("inconsistent WIM boot relocation"));
        }
        encode_header(header, part)?;
        total_bytes = total_bytes
            .checked_add(part.size_bytes)
            .ok_or_else(|| invalid("split WIM aggregate length overflows"))?;
        files.push(WimFile {
            name: part.install_filename()?,
            part_number: part.part_number,
            size_bytes: part.size_bytes,
        });
    }
    if metadata != header.image_count
        || (header.boot_index == 0) != (header.boot_metadata == EMPTY_RESOURCE)
        || seen.contains(&false)
    {
        return Err(invalid(
            "inconsistent WIM image count, boot descriptor or lookup coverage",
        ));
    }
    ranges.sort_unstable();
    if ranges.windows(2).any(|p| p[0].1 > p[1].0) {
        return Err(invalid("overlapping WIM source resources"));
    }
    Ok(WimManifest {
        parts: files,
        total_bytes,
    })
}

fn descriptor(bytes: &mut [u8], resource: WimResource) -> io::Result<()> {
    if resource.stored_size > RESOURCE_SIZE_MASK
        || resource.offset.checked_add(resource.stored_size).is_none()
    {
        return Err(invalid("unencodable WIM resource range"));
    }
    let packed = resource.stored_size | (u64::from(resource.flags) << 56);
    bytes[..8].copy_from_slice(&packed.to_le_bytes());
    bytes[8..16].copy_from_slice(&resource.offset.to_le_bytes());
    bytes[16..24].copy_from_slice(&resource.original_size.to_le_bytes());
    Ok(())
}

fn encode_header(header: &WimHeader, part: &WimSplitPart) -> io::Result<[u8; HEADER_SIZE]> {
    let mut bytes = [0; HEADER_SIZE];
    bytes[..8].copy_from_slice(b"MSWIM\0\0\0");
    bytes[8..12].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
    bytes[12..16].copy_from_slice(&header.version.to_le_bytes());
    bytes[16..20].copy_from_slice(&part.flags.to_le_bytes());
    bytes[20..24].copy_from_slice(&header.chunk_size.to_le_bytes());
    bytes[24..40].copy_from_slice(&header.guid);
    bytes[40..42].copy_from_slice(&part.part_number.to_le_bytes());
    bytes[42..44].copy_from_slice(&part.total_parts.to_le_bytes());
    bytes[44..48].copy_from_slice(&header.image_count.to_le_bytes());
    descriptor(&mut bytes[48..72], part.lookup_table)?;
    descriptor(&mut bytes[72..96], part.xml)?;
    descriptor(&mut bytes[96..120], part.boot_metadata)?;
    bytes[120..124].copy_from_slice(&part.boot_index.to_le_bytes());
    descriptor(&mut bytes[124..148], part.integrity)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wim::{LOOKUP_RECORD_SIZE, plan_wim_split, plan_wim_split_with_integrity};
    use std::io::Cursor;

    #[test]
    fn malformed_internal_layouts_and_new_digests_are_rejected() {
        let mut bytes = vec![0; 312];
        bytes[..8].copy_from_slice(b"MSWIM\0\0\0");
        bytes[8] = 208;
        bytes[13..15].copy_from_slice(&[13, 1]);
        bytes[40..44].copy_from_slice(&[1, 0, 1, 0]);
        bytes[48] = 100;
        bytes[56] = 212;
        bytes[64] = 100;
        for i in 0..2 {
            let at = 212 + i * LOOKUP_RECORD_SIZE;
            bytes[at] = 2;
            bytes[at + 8] = 208 + 2 * i as u8;
            bytes[at + 16] = 2;
            bytes[at + 24] = 1;
        }
        let mut input = Cursor::new(bytes);
        let header = read_wim_header(&mut input).unwrap();
        let plan = plan_wim_split(&mut input, 500).unwrap();
        let tails = [[0; 24]; 2];
        validate(&header, &plan, &tails, 312, 500).unwrap();
        let integrity = plan_wim_split_with_integrity(&mut input, 500).unwrap();
        assert!(validate(&header, &integrity, &tails, 312, 500).is_err());
        for mutation in 0..7 {
            let mut bad = plan.clone();
            let part = &mut bad[0];
            match mutation {
                0 => part.resources[1].lookup_index = u64::MAX,
                1 => part.resources[1].lookup_index = 0,
                2 => part.resources[1].destination_offset += 1,
                3 => part.resources[1].destination_offset -= 1,
                4 => part.total_parts += 1,
                5 => part.flags = HEADER_FLAG_SPANNED,
                _ => part.size_bytes += 1,
            }
            assert!(validate(&header, &bad, &tails, 312, 500).is_err());
        }
    }
}
