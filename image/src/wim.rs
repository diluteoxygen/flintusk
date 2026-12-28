use crate::invalid;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;

pub(crate) mod output;

#[derive(Debug)]
pub(crate) struct PartLimit(&'static str);

impl std::fmt::Display for PartLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PartLimit {}

fn part_limit(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, PartLimit(message))
}

#[cfg(test)]
#[path = "../tests/support/virtual_file.rs"]
mod virtual_file;

const HEADER_SIZE: usize = 208;
const LOOKUP_RECORD_SIZE: usize = 50;
const MAX_SPLIT_PLACEMENTS: u64 = 1_000_000;
const INTEGRITY_CHUNK_SIZE: u32 = 10 * 1024 * 1024;
const HEADER_FLAG_SPANNED: u32 = 0x08;
const RESOURCE_METADATA: u8 = 0x02;
const RESOURCE_COMPRESSED: u8 = 0x04;
const RESOURCE_SIZE_MASK: u64 = (1 << 56) - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WimResource {
    pub flags: u8,
    pub stored_size: u64,
    pub offset: u64,
    pub original_size: u64,
}

const EMPTY_RESOURCE: WimResource = WimResource {
    flags: 0,
    stored_size: 0,
    offset: 0,
    original_size: 0,
};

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

/// Validate the uncompressed lookup table of a standalone WIM 1.13 stream.
/// Each 50-byte record must refer to a resource within the same logical stream.
/// Supports ordinary compressed and uncompressed resources, including metadata.
/// Resource payloads, reference counts and hashes are not verified.
/// Restores the original stream position on success or error.
pub fn validate_wim_lookup_table<R: Read + Seek>(source: &mut R) -> io::Result<()> {
    let position = source.stream_position()?;
    let result =
        parse_header(source).and_then(|header| visit_lookup(source, &header, |_, _, _| Ok(())));
    source.seek(SeekFrom::Start(position))?;
    result
}

/// Validate the optional WIM integrity table header and digest array length.
/// The digest count covers the bytes from the WIM header end through the lookup
/// table end, or zero bytes if the lookup table is absent. Digest contents
/// are not verified.
/// Restores the original stream position on success or error.
pub fn validate_wim_integrity_table<R: Read + Seek>(source: &mut R) -> io::Result<()> {
    let position = source.stream_position()?;
    let result = parse_header(source).and_then(|header| validate_integrity(source, &header));
    source.seek(SeekFrom::Start(position))?;
    result.map(|_| ())
}

/// Visit each checked WIM integrity chunk range and its stored 20-byte digest.
/// An absent or empty table yields no visits. The table structure is validated
/// before visiting, and digests are read one at a time without hashing.
/// A read or visitor error stops traversal, possibly after earlier visits.
/// Restores the original stream position on success or error.
pub fn visit_wim_integrity_digests<R: Read + Seek>(
    source: &mut R,
    mut visit: impl FnMut(Range<u64>, [u8; 20]) -> io::Result<()>,
) -> io::Result<()> {
    let position = source.stream_position()?;
    let result = (|| {
        let header = parse_header(source)?;
        if let Some(chunk_size) = validate_integrity(source, &header)? {
            for range in wim_integrity_chunks(header.lookup_table, chunk_size)? {
                let mut digest = [0; 20];
                source.read_exact(&mut digest)?;
                visit(range, digest)?;
            }
        }
        Ok(())
    })();
    source.seek(SeekFrom::Start(position))?;
    result
}

fn integrity_table_size(covered: u64, chunk_size: u32) -> io::Result<u32> {
    if chunk_size == 0 {
        return Err(invalid("zero WIM integrity chunk size"));
    }
    let count = covered.div_ceil(u64::from(chunk_size));
    u32::try_from(count)
        .ok()
        .and_then(|count| count.checked_mul(20))
        .and_then(|size| size.checked_add(12))
        .ok_or_else(|| invalid("WIM integrity table length overflows"))
}

fn integrity_coverage(lookup_table: WimResource) -> io::Result<Range<u64>> {
    let start = HEADER_SIZE as u64;
    let end = if lookup_table == EMPTY_RESOURCE {
        start
    } else {
        lookup_table
            .offset
            .checked_add(lookup_table.stored_size)
            .filter(|&end| end >= start)
            .ok_or_else(|| invalid("invalid WIM integrity coverage range"))?
    };
    Ok(start..end)
}

/// Iterate over absolute byte ranges covered by a WIM integrity table.
/// The ranges start after the header and end at the lookup table end, excluding
/// subsequent XML and integrity data. An absent lookup table yields no ranges.
/// Rejects invalid coverage and chunk sizes that cannot fit an integrity table.
pub fn wim_integrity_chunks(
    lookup_table: WimResource,
    chunk_size: u32,
) -> io::Result<impl ExactSizeIterator<Item = Range<u64>>> {
    let coverage = integrity_coverage(lookup_table)?;
    let count = (integrity_table_size(coverage.end - coverage.start, chunk_size)? - 12) / 20;
    let chunk_size = u64::from(chunk_size);
    Ok((0..count).map(move |index| {
        let start = coverage.start + u64::from(index) * chunk_size;
        start..start + chunk_size.min(coverage.end - start)
    }))
}

fn validate_integrity<R: Read + Seek>(
    source: &mut R,
    header: &WimHeader,
) -> io::Result<Option<u32>> {
    let table = header.integrity;
    if table == EMPTY_RESOURCE {
        return Ok(None);
    }
    if table.flags != 0 || table.stored_size != table.original_size {
        return Err(invalid("unsupported WIM integrity table layout"));
    }
    if table.stored_size < 12 {
        return Err(invalid("truncated WIM integrity table header"));
    }
    let coverage = integrity_coverage(header.lookup_table)?;
    if table.offset < coverage.end {
        return Err(invalid(
            "WIM integrity table starts before lookup table end",
        ));
    }
    let covered = coverage.end - coverage.start;
    source.seek(SeekFrom::Start(table.offset))?;
    let mut bytes = [0; 12];
    source.read_exact(&mut bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            invalid("truncated WIM integrity table header")
        } else {
            error
        }
    })?;
    let length = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    let count = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let chunk_size = u32::from_le_bytes(bytes[8..].try_into().unwrap());
    let expected_length = integrity_table_size(covered, chunk_size)?;
    if length != expected_length || u64::from(length) != table.stored_size {
        return Err(invalid("inconsistent WIM integrity table length"));
    }
    if count != (expected_length - 12) / 20 {
        return Err(invalid("inconsistent WIM integrity digest count"));
    }
    Ok(Some(chunk_size))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WimResourcePlacement {
    pub lookup_index: u64,
    pub resource: WimResource,
    pub destination_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WimSplitPart {
    pub part_number: u16,
    pub total_parts: u16,
    pub flags: u32,
    pub size_bytes: u64,
    pub resources: Vec<WimResourcePlacement>,
    pub lookup_table: WimResource,
    pub xml: WimResource,
    pub boot_metadata: WimResource,
    pub boot_index: u32,
    pub integrity: WimResource,
}

impl WimSplitPart {
    /// Iterate over the payload placements in destination offset order, leaving
    /// lookup order intact. Validate the entire contiguous payload before yielding
    /// any placements. Empty resources at a shared offset precede nonempty ones.
    pub fn resources_in_destination_order(
        &self,
    ) -> io::Result<impl ExactSizeIterator<Item = &WimResourcePlacement>> {
        let mut resources = self.resources.iter().collect::<Vec<_>>();
        resources.sort_by_key(|p| (p.destination_offset, p.resource.stored_size));

        let mut offset = HEADER_SIZE as u64;
        for placement in &resources {
            if placement.destination_offset != offset {
                return Err(invalid("noncontiguous WIM resource placement"));
            }
            offset = offset
                .checked_add(placement.resource.stored_size)
                .ok_or_else(|| invalid("WIM resource placement range overflows"))?;
        }
        let payload_end = [self.lookup_table, self.xml]
            .into_iter()
            .filter(|resource| *resource != EMPTY_RESOURCE)
            .map(|resource| resource.offset)
            .min()
            .unwrap_or(HEADER_SIZE as u64);
        if offset != payload_end || offset > self.size_bytes {
            return Err(invalid("invalid WIM resource payload end"));
        }
        Ok(resources.into_iter())
    }

    /// Visit stored resource bytes in destination order in chunks of at most 64 KiB.
    /// Validate all placement and source ranges before visiting. Empty resources
    /// yield no bytes. Chunks for each placement follow in byte order, and lookup
    /// order is preserved. A read or visitor error stops traversal, possibly after
    /// earlier visits. Restores the original stream position on success or error.
    pub fn visit_resource_bytes<R: Read + Seek>(
        &self,
        source: &mut R,
        mut visit: impl FnMut(&WimResourcePlacement, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let position = source.stream_position()?;
        let result = (|| {
            let resources = self.resources_in_destination_order()?;
            let size = source.seek(SeekFrom::End(0))?;
            for placement in &self.resources {
                let resource = placement.resource;
                validate_resource_range(resource.offset, resource.stored_size, size)?;
            }
            let mut buffer = [0; 64 * 1024];
            for placement in resources {
                let mut remaining = placement.resource.stored_size;
                if remaining == 0 {
                    continue;
                }
                source.seek(SeekFrom::Start(placement.resource.offset))?;
                while remaining != 0 {
                    let count = remaining.min(buffer.len() as u64) as usize;
                    source.read_exact(&mut buffer[..count])?;
                    visit(placement, &buffer[..count])?;
                    remaining -= count as u64;
                }
            }
            Ok(())
        })();
        source.seek(SeekFrom::Start(position))?;
        result
    }

    fn validate_lookup_destination(&self) -> io::Result<()> {
        if self.lookup_table.flags & !RESOURCE_METADATA != 0 {
            return Err(invalid("unsupported WIM lookup table flags"));
        }
        let resources = self.resources_in_destination_order()?;
        let lookup_size = (resources.len() as u64)
            .checked_mul(LOOKUP_RECORD_SIZE as u64)
            .ok_or_else(|| invalid("WIM lookup table size overflows"))?;
        if self.lookup_table.stored_size != lookup_size
            || self.lookup_table.original_size != lookup_size
            || (lookup_size == 0 && self.lookup_table != EMPTY_RESOURCE)
        {
            return Err(invalid("inconsistent WIM lookup table size"));
        }
        let coverage = integrity_coverage(self.lookup_table)?;
        let end = coverage.end;
        let expected_end = if self.xml != EMPTY_RESOURCE {
            self.xml.offset
        } else if self.integrity != EMPTY_RESOURCE {
            self.integrity.offset
        } else {
            self.size_bytes
        };
        if end != expected_end
            || end > self.size_bytes
            || (self.integrity != EMPTY_RESOURCE && end > self.integrity.offset)
        {
            return Err(invalid("invalid WIM lookup table placement"));
        }
        if self.integrity != EMPTY_RESOURCE {
            if self.xml != EMPTY_RESOURCE
                && self.xml.offset.checked_add(self.xml.stored_size) != Some(self.integrity.offset)
            {
                return Err(invalid("invalid WIM XML placement"));
            }
            let size = u64::from(integrity_table_size(
                coverage.end - coverage.start,
                INTEGRITY_CHUNK_SIZE,
            )?);
            if self.integrity.flags != 0
                || self.integrity.stored_size != size
                || self.integrity.original_size != size
                || self.integrity.offset.checked_add(size) != Some(self.size_bytes)
            {
                return Err(invalid("invalid WIM integrity table placement"));
            }
        }
        Ok(())
    }

    /// Visit the original 50-byte lookup records in planned lookup order.
    /// Validate the destination layout before visiting any records.
    /// Check each source index and resource descriptor before visiting its record.
    /// Reference counts and digest bytes are preserved verbatim. A read or visitor
    /// error stops traversal, possibly after earlier visits. Restores the original
    /// stream position on success or error.
    pub fn visit_lookup_records<R: Read + Seek>(
        &self,
        source: &mut R,
        mut visit: impl FnMut(&WimResourcePlacement, &[u8; LOOKUP_RECORD_SIZE]) -> io::Result<()>,
    ) -> io::Result<()> {
        let position = source.stream_position()?;
        let result = (|| {
            self.validate_lookup_destination()?;
            let header = parse_header(source)?;
            let count = lookup_record_count(&header)?;
            let size = source.seek(SeekFrom::End(0))?;
            let mut record = [0; LOOKUP_RECORD_SIZE];
            for placement in &self.resources {
                if placement.lookup_index >= count {
                    return Err(invalid("WIM lookup index outside table"));
                }
                let offset =
                    header.lookup_table.offset + placement.lookup_index * LOOKUP_RECORD_SIZE as u64;
                source.seek(SeekFrom::Start(offset))?;
                source.read_exact(&mut record)?;
                let resource = parse_lookup_resource(&record, &header, size)?;
                if resource != placement.resource {
                    return Err(invalid("incompatible WIM lookup resource descriptor"));
                }
                visit(placement, &record)?;
            }
            Ok(())
        })();
        source.seek(SeekFrom::Start(position))?;
        result
    }

    /// Visit the original header's stored XML bytes in chunks of at most 64 KiB.
    /// Check the source range and the relocated XML layout before visiting.
    /// Absent XML yields no visits. A read or visitor error stops traversal,
    /// possibly after earlier visits. Restores the stream position on success or error.
    pub fn visit_xml_bytes<R: Read + Seek>(
        &self,
        source: &mut R,
        mut visit: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let position = source.stream_position()?;
        let result = (|| {
            let xml = parse_header(source)?.xml;
            let relocated = if xml.stored_size == 0 && xml.original_size == 0 {
                EMPTY_RESOURCE
            } else {
                WimResource {
                    offset: self.xml.offset,
                    ..xml
                }
            };
            if self.xml != relocated {
                return Err(invalid("incompatible WIM XML descriptor"));
            }
            self.validate_lookup_destination()?;
            if relocated == EMPTY_RESOURCE {
                return Ok(());
            }
            let xml_end = self
                .xml
                .offset
                .checked_add(self.xml.stored_size)
                .ok_or_else(|| invalid("WIM XML range overflows"))?;
            let expected_end = if self.integrity == EMPTY_RESOURCE {
                self.size_bytes
            } else {
                self.integrity.offset
            };
            if xml_end != expected_end || xml_end > self.size_bytes {
                return Err(invalid("invalid WIM XML placement"));
            }
            source.seek(SeekFrom::Start(xml.offset))?;
            let mut buffer = [0; 64 * 1024];
            let mut remaining = xml.stored_size;
            while remaining != 0 {
                let count = remaining.min(buffer.len() as u64) as usize;
                source.read_exact(&mut buffer[..count])?;
                visit(&buffer[..count])?;
                remaining -= count as u64;
            }
            Ok(())
        })();
        source.seek(SeekFrom::Start(position))?;
        result
    }

    /// Return the Windows installation split filename for this part.
    pub fn install_filename(&self) -> io::Result<String> {
        if self.part_number == 0 || self.part_number > self.total_parts {
            return Err(invalid("invalid WIM part number"));
        }
        Ok(install_filename(self.part_number))
    }
}

fn install_filename(part_number: u16) -> String {
    if part_number == 1 {
        "install.swm".into()
    } else {
        format!("install{part_number}.swm")
    }
}

struct PartPlacement {
    covered_bytes: u64,
    resources: Vec<WimResourcePlacement>,
}

/// Plan whole lookup resources in ascending file offset order, reserving all
/// image metadata in part one. Each part budgets the header, stored XML and one
/// lookup record per placed resource. Boot metadata is represented by its
/// lookup record. The original integrity table is structurally validated but
/// is not carried forward.
/// Plans are limited to one million lookup records. A boot metadata resource
/// must match a referenced metadata lookup record.
/// Layout is header, file resources, image metadata, local lookup table, then XML.
/// Placements are in lookup table order: metadata in source lookup order first,
/// followed by compressed files, then uncompressed files, each in ascending
/// source offset order within the part.
/// Placements retain source descriptors and supply their part-local offsets.
/// Each lookup record will use the containing part number. XML retains its
/// source encoding. A single-part plan retains the relocated boot metadata
/// descriptor and index. Multipart plans clear both header fields while
/// retaining the image metadata records in part one. Multipart headers set
/// the spanned flag; single-part headers retain the source flags.
/// Part numbers are one-based, with at most 65,535 parts. Lookup indices
/// are zero-based.
/// Restores the original stream position on success or error.
pub fn plan_wim_split<R: Read + Seek>(
    source: &mut R,
    part_size_limit: u64,
) -> io::Result<Vec<WimSplitPart>> {
    plan_wim_split_with_budget(source, part_size_limit, false)
}

/// Plan a split with a new integrity table after each part’s XML, using
/// 10 MiB chunks covering the bytes from the header end through the lookup
/// table end. Includes the table in each part’s size limit and layout.
/// Source integrity tables are structurally validated. No digests are generated.
/// Restores the original stream position on success or error.
pub fn plan_wim_split_with_integrity<R: Read + Seek>(
    source: &mut R,
    part_size_limit: u64,
) -> io::Result<Vec<WimSplitPart>> {
    plan_wim_split_with_budget(source, part_size_limit, true)
}

fn plan_wim_split_with_budget<R: Read + Seek>(
    source: &mut R,
    part_size_limit: u64,
    integrity: bool,
) -> io::Result<Vec<WimSplitPart>> {
    let position = source.stream_position()?;
    let result = plan_split(source, part_size_limit, integrity, |_| {});
    source.seek(SeekFrom::Start(position))?;
    result
}

fn plan_split<R: Read + Seek>(
    source: &mut R,
    limit: u64,
    integrity: bool,
    mut record_tail: impl FnMut([u8; 24]),
) -> io::Result<Vec<WimSplitPart>> {
    let header = parse_header(source)?;
    validate_integrity(source, &header)?;
    if header.lookup_table.stored_size / LOOKUP_RECORD_SIZE as u64 > MAX_SPLIT_PLACEMENTS {
        return Err(invalid("too many WIM resource placements"));
    }
    let overhead = (HEADER_SIZE as u64)
        .checked_add(header.xml.stored_size)
        .ok_or_else(|| invalid("WIM part overhead overflows"))?;
    let part_size = |covered: u64| -> io::Result<u64> {
        let table_size = if integrity {
            u64::from(integrity_table_size(covered, INTEGRITY_CHUNK_SIZE)?)
        } else {
            0
        };
        overhead
            .checked_add(covered)
            .and_then(|size| size.checked_add(table_size))
            .ok_or_else(|| invalid("WIM part size overflows"))
    };
    if part_size(0)? > limit {
        return Err(part_limit("WIM part overhead exceeds size limit"));
    }
    let empty_part = || PartPlacement {
        covered_bytes: 0,
        resources: Vec::new(),
    };
    let mut parts = vec![empty_part()];
    let boot = header.boot_metadata;
    let mut boot_matched =
        header.boot_index == 0 && boot.stored_size == 0 && boot.original_size == 0;
    let mut metadata = Vec::new();
    let mut files = Vec::new();
    visit_lookup(source, &header, |lookup_index, resource, tail| {
        record_tail(tail);
        let placement = WimResourcePlacement {
            lookup_index,
            resource,
            destination_offset: 0,
        };
        if resource.flags & RESOURCE_METADATA != 0 {
            if tail[..4] != [0; 4] && boot.stored_size != 0 && resource == boot {
                boot_matched = true;
            }
            metadata.push(placement);
        } else {
            files.push(placement);
        }
        Ok(())
    })?;
    if !boot_matched {
        return Err(invalid("WIM boot metadata has no matching lookup record"));
    }
    files.sort_unstable_by_key(|p| (p.resource.offset, p.lookup_index));
    // Reserve metadata space before grouping files into parts.
    for placement in metadata.into_iter().chain(files) {
        let cost = placement
            .resource
            .stored_size
            .checked_add(LOOKUP_RECORD_SIZE as u64)
            .ok_or_else(|| invalid("WIM resource placement size overflows"))?;
        if part_size(cost)? > limit {
            return Err(part_limit("WIM resource exceeds part size limit"));
        }
        let candidate = parts.last().unwrap().covered_bytes.checked_add(cost);
        if !candidate.is_some_and(|covered| part_size(covered).is_ok_and(|size| size <= limit)) {
            if placement.resource.flags & RESOURCE_METADATA != 0 {
                return Err(part_limit("WIM metadata exceeds first part size limit"));
            }
            if parts.len() == usize::from(u16::MAX) {
                return Err(part_limit("too many WIM parts"));
            }
            parts.push(empty_part());
        }
        let part = parts.last_mut().unwrap();
        part.covered_bytes = part
            .covered_bytes
            .checked_add(cost)
            .ok_or_else(|| invalid("WIM part size overflows"))?;
        part.resources.push(placement);
    }
    let total_parts = u16::try_from(parts.len()).map_err(|_| part_limit("too many WIM parts"))?;
    parts
        .into_iter()
        .zip(1..=total_parts)
        .map(|(part, part_number)| {
            layout_part(
                &header,
                part.resources,
                part_size(part.covered_bytes)?,
                part_number,
                total_parts,
                limit,
                integrity,
            )
        })
        .collect()
}

fn layout_part(
    header: &WimHeader,
    mut resources: Vec<WimResourcePlacement>,
    budget: u64,
    part_number: u16,
    total_parts: u16,
    limit: u64,
    integrity: bool,
) -> io::Result<WimSplitPart> {
    let single_part = total_parts == 1;
    let mut offset = HEADER_SIZE as u64;
    let mut boot_metadata = EMPTY_RESOURCE;
    let mut place = |resource: WimResource| -> io::Result<WimResource> {
        let relocated = WimResource { offset, ..resource };
        offset = offset
            .checked_add(resource.stored_size)
            .ok_or_else(|| invalid("WIM part layout overflows"))?;
        Ok(relocated)
    };
    let metadata_count = resources.partition_point(|p| p.resource.flags & RESOURCE_METADATA != 0);
    let (metadata, files) = resources.split_at_mut(metadata_count);
    // wimlib copies compressed file resources before writing uncompressed ones.
    files.sort_by_key(|p| p.resource.flags & RESOURCE_COMPRESSED == 0);
    for placement in files.iter_mut().chain(metadata) {
        let relocated = place(placement.resource)?;
        placement.destination_offset = relocated.offset;
        if single_part
            && placement.resource.stored_size != 0
            && placement.resource == header.boot_metadata
            && boot_metadata == EMPTY_RESOURCE
        {
            boot_metadata = relocated;
        }
    }
    let lookup_size = (resources.len() as u64)
        .checked_mul(LOOKUP_RECORD_SIZE as u64)
        .filter(|size| *size <= RESOURCE_SIZE_MASK)
        .ok_or_else(|| invalid("WIM lookup table size overflows"))?;
    let lookup_table = if lookup_size == 0 {
        EMPTY_RESOURCE
    } else {
        place(WimResource {
            flags: RESOURCE_METADATA,
            stored_size: lookup_size,
            offset: 0,
            original_size: lookup_size,
        })?
    };
    let xml = if header.xml.stored_size == 0 && header.xml.original_size == 0 {
        EMPTY_RESOURCE
    } else {
        place(header.xml)?
    };
    let integrity = if integrity {
        let coverage = integrity_coverage(lookup_table)?;
        let covered = coverage.end - coverage.start;
        let size = u64::from(integrity_table_size(covered, INTEGRITY_CHUNK_SIZE)?);
        place(WimResource {
            flags: 0,
            stored_size: size,
            offset: 0,
            original_size: size,
        })?
    } else {
        EMPTY_RESOURCE
    };
    if offset != budget || offset > limit {
        return Err(invalid(
            "WIM part layout exceeds or differs from placement budget",
        ));
    }
    Ok(WimSplitPart {
        part_number,
        total_parts,
        flags: if single_part {
            header.flags
        } else {
            header.flags | HEADER_FLAG_SPANNED
        },
        size_bytes: offset,
        resources,
        lookup_table,
        xml,
        boot_metadata,
        boot_index: if single_part { header.boot_index } else { 0 },
        integrity,
    })
}

fn visit_lookup<R: Read + Seek>(
    source: &mut R,
    header: &WimHeader,
    mut visit: impl FnMut(u64, WimResource, [u8; 24]) -> io::Result<()>,
) -> io::Result<()> {
    let count = lookup_record_count(header)?;
    let table = header.lookup_table;
    let size = source.seek(SeekFrom::End(0))?;
    source.seek(SeekFrom::Start(table.offset))?;
    let mut records = io::BufReader::new(source.take(table.stored_size));
    let mut bytes = [0; LOOKUP_RECORD_SIZE];
    for index in 0..count {
        records.read_exact(&mut bytes)?;
        visit(
            index,
            parse_lookup_resource(&bytes, header, size)?,
            bytes[26..].try_into().unwrap(),
        )?;
    }
    Ok(())
}

fn lookup_record_count(header: &WimHeader) -> io::Result<u64> {
    if header.version != 0x10d00 || header.total_parts != 1 {
        return Err(invalid("unsupported WIM version or split layout"));
    }
    let table = header.lookup_table;
    if table.flags & !RESOURCE_METADATA != 0 || table.stored_size != table.original_size {
        return Err(invalid("unsupported WIM lookup table layout"));
    }
    if !table.stored_size.is_multiple_of(LOOKUP_RECORD_SIZE as u64) {
        return Err(invalid("misaligned WIM lookup table"));
    }
    Ok(table.stored_size / LOOKUP_RECORD_SIZE as u64)
}

fn parse_lookup_resource(
    bytes: &[u8; LOOKUP_RECORD_SIZE],
    header: &WimHeader,
    size: u64,
) -> io::Result<WimResource> {
    let resource = parse_resource(&bytes[..24], size)?;
    let part = u16::from_le_bytes(bytes[24..26].try_into().unwrap());
    if part != header.part_number {
        return Err(invalid("unsupported WIM resource part number"));
    }
    if resource.flags & !(RESOURCE_METADATA | RESOURCE_COMPRESSED) != 0 {
        return Err(invalid("unsupported WIM lookup resource layout"));
    }
    if resource.flags & RESOURCE_COMPRESSED == 0 && resource.stored_size != resource.original_size {
        return Err(invalid("inconsistent uncompressed WIM resource size"));
    }
    Ok(resource)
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
    validate_resource_range(offset, stored_size, size)?;
    Ok(WimResource {
        flags: (packed_size >> 56) as u8,
        stored_size,
        offset,
        original_size,
    })
}

fn validate_resource_range(offset: u64, stored_size: u64, size: u64) -> io::Result<()> {
    let end = offset
        .checked_add(stored_size)
        .ok_or_else(|| invalid("WIM resource range overflows"))?;
    if end > size || (stored_size != 0 && offset < HEADER_SIZE as u64) {
        return Err(invalid("WIM resource outside data area"));
    }
    Ok(())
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

    fn lookup_fixture() -> Vec<u8> {
        let mut bytes = vec![0; 2128];
        bytes[..208].copy_from_slice(&header());
        resource(&mut bytes, 48, 2, 100, 2028, 100);
        bytes[124..148].fill(0);
        for (at, flags, stored, original) in [(2028, 2, 12, 12), (2078, 4, 8, 32)] {
            resource(
                &mut bytes,
                at,
                flags,
                stored,
                256 + (at - 2028) as u64,
                original,
            );
            bytes[at + 24..at + 26].copy_from_slice(&1u16.to_le_bytes());
            bytes[at + 26..at + 30].copy_from_slice(&1u32.to_le_bytes());
            bytes[at + 30..at + 50].fill(0x42);
        }
        bytes
    }

    fn split_fixture(records: &[(u8, u64)]) -> std::fs::File {
        let mut bytes = header().to_vec();
        bytes[72..148].fill(0);
        let table_size = records.len() as u64 * 50;
        resource(&mut bytes, 48, 2, table_size, 208, table_size);
        bytes.resize(208 + table_size as usize, 0);
        let mut offset = bytes.len() as u64;
        for (index, &(flags, size)) in records.iter().enumerate() {
            let at = 208 + index * 50;
            resource(&mut bytes, at, flags, size, offset, size);
            bytes[at + 24..at + 26].copy_from_slice(&1u16.to_le_bytes());
            offset += size;
        }
        fixture(&bytes, offset)
    }

    #[test]
    fn split_multi_image_permuted_lookup_order() {
        // Descriptors and expected placements from a two-image LZX WIM split
        // with wimlib 1.14.4. Resource 3 is shared by both images.
        let descriptors = [
            (6, 240, 1_040_876, 512),
            (6, 232, 1_732_768, 512),
            (0, 240_000, 208, 240_000),
            (0, 350_000, 240_208, 350_000),
            (4, 450_668, 590_208, 650_000),
            (0, 240_000, 1_042_098, 240_000),
            (4, 450_670, 1_282_098, 650_000),
        ];
        let table_offset = 1_733_000;
        for (permutation, metadata_order) in [
            ([0, 1, 6, 5, 4, 3, 2], [0, 1]),
            ([4, 0, 6, 2, 1, 5, 3], [0, 1]),
            ([1, 6, 5, 4, 3, 2, 0], [1, 0]),
        ] {
            let mut bytes = vec![0x5a; 1_734_828];
            bytes[..208].copy_from_slice(&header());
            bytes[96..148].fill(0);
            resource(&mut bytes, 48, 2, 350, table_offset as u64, 350);
            resource(&mut bytes, 72, 2, 1478, 1_733_350, 1478);
            for (index, &id) in permutation.iter().enumerate() {
                let at = table_offset + index * 50;
                let (flags, stored, offset, original) = descriptors[id];
                resource(&mut bytes, at, flags, stored, offset, original);
                bytes[at + 24..at + 26].copy_from_slice(&1u16.to_le_bytes());
                let references = if id == 3 { 2u32 } else { 1 };
                bytes[at + 26..at + 30].copy_from_slice(&references.to_le_bytes());
                bytes[at + 30..at + 50].fill(id as u8);
            }
            let mut file = fixture(&bytes, bytes.len() as u64);
            for (limit, metadata_offset, first_files, second_files) in [
                (
                    10 * 1024 * 1024,
                    1_731_546,
                    &[
                        (4, 208),
                        (6, 450_876),
                        (2, 901_546),
                        (3, 1_141_546),
                        (5, 1_491_546),
                    ][..],
                    &[][..],
                ),
                (
                    1024 * 1024,
                    1_040_876,
                    &[(4, 208), (2, 450_876), (3, 690_876)][..],
                    &[(6, 208), (5, 450_878)][..],
                ),
                (
                    1536 * 1024,
                    1_280_876,
                    &[(4, 208), (2, 450_876), (3, 690_876), (5, 1_040_876)][..],
                    &[(6, 208)][..],
                ),
            ] {
                let first_metadata = metadata_order[0];
                let expected_first = [
                    (first_metadata, metadata_offset),
                    (
                        metadata_order[1],
                        metadata_offset + descriptors[first_metadata].1,
                    ),
                ]
                .into_iter()
                .chain(first_files.iter().copied())
                .collect::<Vec<_>>();
                let parts = plan_wim_split(&mut file, limit).unwrap();
                assert_eq!(file.stream_position().unwrap(), 17);
                assert_eq!(parts.len(), if second_files.is_empty() { 1 } else { 2 });
                for (part, expected) in parts.iter().zip([expected_first.as_slice(), second_files])
                {
                    let expected = expected
                        .iter()
                        .map(|&(id, destination_offset)| {
                            let (flags, stored_size, offset, original_size) = descriptors[id];
                            WimResourcePlacement {
                                lookup_index: permutation
                                    .iter()
                                    .position(|&entry| entry == id)
                                    .unwrap() as u64,
                                resource: WimResource {
                                    flags,
                                    stored_size,
                                    offset,
                                    original_size,
                                },
                                destination_offset,
                            }
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(part.resources, expected);
                }
            }
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut after = Vec::new();
            file.read_to_end(&mut after).unwrap();
            assert!(after == bytes);
        }
    }

    #[test]
    fn split_reference_soft_limit_and_hard_size_boundaries() {
        // wimlib 1.14.4 grouped five 420000-byte files and 728 bytes of
        // metadata by stored resource bytes, excluding header, XML and lookup.
        // Its parts could exceed the requested limit by the omitted overhead.
        let mut file = split_fixture(&[
            (2, 728),
            (0, 420_000),
            (0, 420_000),
            (0, 420_000),
            (0, 420_000),
            (0, 420_000),
        ]);
        let xml_offset = file.metadata().unwrap().len();
        let mut xml_descriptor = [0; 24];
        resource(&mut xml_descriptor, 0, 2, 786, xml_offset, 786);
        file.seek(SeekFrom::Start(72)).unwrap();
        file.write_all(&xml_descriptor).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(&[0x5a; 786]).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut before = Vec::new();
        file.read_to_end(&mut before).unwrap();

        let cases: &[(&[u64], &[u64], &[usize])] = &[
            (&[419_999, 420_000, 420_001, 421_043], &[], &[]),
            (
                &[421_044, 421_045, 421_821],
                &[1_772, 421_044, 421_044, 421_044, 421_044, 421_044],
                &[1, 1, 1, 1, 1, 1],
            ),
            (
                &[421_822, 421_823, 840_727, 840_728, 840_729, 841_093],
                &[421_822, 421_044, 421_044, 421_044, 421_044],
                &[2, 1, 1, 1, 1],
            ),
            (
                &[841_094, 841_095, 841_871],
                &[421_822, 841_094, 841_094],
                &[2, 2, 2],
            ),
            (
                &[841_872, 841_873],
                &[841_872, 841_094, 421_044],
                &[3, 2, 1],
            ),
        ];
        for (limit, sizes, groups) in cases.iter().flat_map(|&(limits, sizes, groups)| {
            limits.iter().map(move |&limit| (limit, sizes, groups))
        }) {
            file.seek(SeekFrom::Start(17)).unwrap();
            let result = plan_wim_split(&mut file, limit);
            assert_eq!(file.stream_position().unwrap(), 17);
            if sizes.is_empty() {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            } else {
                let parts = result.unwrap();
                assert_eq!(
                    parts.iter().map(|p| p.size_bytes).collect::<Vec<_>>(),
                    sizes
                );
                assert_eq!(
                    parts.iter().map(|p| p.resources.len()).collect::<Vec<_>>(),
                    groups
                );
                assert_eq!(
                    parts
                        .iter()
                        .flat_map(|p| p.resources.iter().map(|r| r.lookup_index))
                        .collect::<Vec<_>>(),
                    [0, 1, 2, 3, 4, 5]
                );
                for part in parts {
                    assert!(part.size_bytes <= limit);
                    assert_eq!(part.xml.stored_size, 786);
                    assert_eq!(part.xml.offset + 786, part.size_bytes);
                    assert_eq!(
                        part.lookup_table.stored_size,
                        part.resources.len() as u64 * 50
                    );
                    assert_eq!(
                        part.lookup_table.offset + part.lookup_table.stored_size,
                        part.xml.offset
                    );
                }
            }
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut after = Vec::new();
            file.read_to_end(&mut after).unwrap();
            assert!(after == before);
        }
    }

    #[test]
    fn split_reference_metadata_only_limit() {
        // An empty captured image had 128 bytes of metadata and 762 of XML.
        // wimlib emitted a 1148-byte part even below the metadata size.
        let mut file = split_fixture(&[(2, 128)]);
        let xml_offset = file.metadata().unwrap().len();
        let mut descriptor = [0; 24];
        resource(&mut descriptor, 0, 2, 762, xml_offset, 762);
        file.seek(SeekFrom::Start(72)).unwrap();
        file.write_all(&descriptor).unwrap();
        file.set_len(xml_offset + 762).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut before = Vec::new();
        file.read_to_end(&mut before).unwrap();
        for limit in [127, 128, 129, 969, 970, 971, 1147, 1148, 1149] {
            file.seek(SeekFrom::Start(17)).unwrap();
            let result = plan_wim_split(&mut file, limit);
            assert_eq!(file.stream_position().unwrap(), 17);
            if limit < 1148 {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            } else {
                let parts = result.unwrap();
                assert_eq!(parts.len(), 1);
                assert_eq!(parts[0].size_bytes, 1148);
                assert_eq!(parts[0].resources.len(), 1);
                assert_eq!(parts[0].resources[0].destination_offset, 208);
                assert_eq!(parts[0].lookup_table.offset, 336);
                assert_eq!(parts[0].xml.offset, 386);
            }
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut after = Vec::new();
            file.read_to_end(&mut after).unwrap();
            assert!(after == before);
        }
    }

    #[test]
    fn split_resource_iterator_destination_order() {
        let mut file = split_fixture(&[(2, 10), (0, 20), (4, 30), (6, 40), (0, 0)]);
        for integrity in [false, true] {
            let parts = plan_wim_split_with_budget(&mut file, 1024, integrity).unwrap();
            let part = &parts[0];
            let lookup_order = part.resources.clone();
            let resources = part.resources_in_destination_order().unwrap();
            assert_eq!(resources.len(), 5);
            assert_eq!(
                resources
                    .map(|p| (p.lookup_index, p.destination_offset))
                    .collect::<Vec<_>>(),
                [(2, 208), (1, 238), (4, 258), (0, 258), (3, 268)]
            );
            assert_eq!(part.lookup_table.offset, 308);
            assert_eq!(part.resources, lookup_order);
            assert_eq!(
                part.resources
                    .iter()
                    .map(|p| p.lookup_index)
                    .collect::<Vec<_>>(),
                [0, 3, 2, 1, 4]
            );
        }
    }

    #[test]
    fn split_lookup_records_planned_order() {
        for integrity in [false, true] {
            let mut file = split_fixture(&[(2, 10), (0, 20), (4, 30), (6, 40), (0, 0)]);
            let mut expected = Vec::new();
            for index in 0..5u64 {
                let offset = 208 + index * 50;
                file.seek(SeekFrom::Start(offset + 26)).unwrap();
                file.write_all(&(0x1020_3040 + index as u32).to_le_bytes())
                    .unwrap();
                let digest =
                    std::array::from_fn::<_, 20, _>(|byte| (index * 20 + byte as u64) as u8);
                file.write_all(&digest).unwrap();
                file.seek(SeekFrom::Start(offset)).unwrap();
                let mut record = [0; 50];
                file.read_exact(&mut record).unwrap();
                expected.push(record);
            }
            file.seek(SeekFrom::Start(17)).unwrap();
            let parts = plan_wim_split_with_budget(&mut file, 1024, integrity).unwrap();
            let mut indices = Vec::new();
            parts[0]
                .visit_lookup_records(&mut file, |placement, record| {
                    indices.push(placement.lookup_index);
                    assert_eq!(*record, expected[placement.lookup_index as usize]);
                    Ok(())
                })
                .unwrap();
            assert_eq!(indices, [0, 3, 2, 1, 4]);
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_lookup_records_empty_part() {
        let mut file = split_fixture(&[]);
        for integrity in [false, true] {
            let part = plan_wim_split_with_budget(&mut file, 1024, integrity)
                .unwrap()
                .remove(0);
            part.visit_lookup_records(&mut file, |_, _| panic!("unexpected record"))
                .unwrap();
            assert_eq!(file.stream_position().unwrap(), 17);
            let mut malformed = part;
            malformed.lookup_table.offset = 208;
            assert_eq!(
                malformed
                    .visit_lookup_records(&mut file, |_, _| panic!("unexpected record"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_lookup_records_rejects_destination_layout() {
        for integrity in [false, true] {
            for mut file in [split_fixture(&[(0, 40), (0, 40)]), xml_fixture(&[42; 8])] {
                let part = plan_wim_split_with_budget(&mut file, 1024, integrity)
                    .unwrap()
                    .remove(0);
                for table in [
                    WimResource {
                        offset: part.lookup_table.offset - 1,
                        ..part.lookup_table
                    },
                    WimResource {
                        stored_size: 50,
                        original_size: 50,
                        ..part.lookup_table
                    },
                    WimResource {
                        stored_size: 150,
                        original_size: 150,
                        ..part.lookup_table
                    },
                    WimResource {
                        original_size: 50,
                        ..part.lookup_table
                    },
                    WimResource {
                        offset: part.lookup_table.offset + 1,
                        ..part.lookup_table
                    },
                    EMPTY_RESOURCE,
                ] {
                    let malformed = WimSplitPart {
                        lookup_table: table,
                        ..part.clone()
                    };
                    assert_eq!(
                        malformed
                            .visit_lookup_records(&mut file, |_, _| panic!("unexpected record"))
                            .unwrap_err()
                            .kind(),
                        io::ErrorKind::InvalidData
                    );
                    assert_eq!(file.stream_position().unwrap(), 17);
                }
                let mut malformed = part.clone();
                malformed.resources[1].destination_offset -= 1;
                assert_eq!(
                    malformed
                        .visit_lookup_records(&mut file, |_, _| panic!("unexpected record"))
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
                assert_eq!(file.stream_position().unwrap(), 17);

                if integrity && part.xml != EMPTY_RESOURCE {
                    let mut malformed = part.clone();
                    malformed.integrity.offset = part.xml.offset - 1;
                    assert_eq!(
                        malformed
                            .visit_lookup_records(&mut file, |_, _| panic!("unexpected record"))
                            .unwrap_err()
                            .kind(),
                        io::ErrorKind::InvalidData
                    );
                    assert_eq!(file.stream_position().unwrap(), 17);
                }

                let mut malformed = part;
                if malformed.xml != EMPTY_RESOURCE {
                    malformed.xml.offset -= 1;
                } else if integrity {
                    malformed.integrity.offset -= 1;
                } else {
                    malformed.size_bytes -= 1;
                }
                assert_eq!(
                    malformed
                        .visit_lookup_records(&mut file, |_, _| panic!("unexpected record"))
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
                assert_eq!(file.stream_position().unwrap(), 17);
            }
        }
    }

    fn assert_invalid_destination(part: &WimSplitPart, file: &mut std::fs::File) {
        let mut count = 0;
        let lookup = part.visit_lookup_records(file, |_, _| {
            count += 1;
            Ok(())
        });
        assert_eq!(lookup.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(count, 0);
        assert_eq!(file.stream_position().unwrap(), 17);

        let xml = part.visit_xml_bytes(file, |_| {
            count += 1;
            Ok(())
        });
        assert_eq!(xml.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(count, 0);
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    fn assert_invalid_lookup_flags(mut file: std::fs::File) {
        for integrity in [false, true] {
            let mut part = plan_wim_split_with_budget(&mut file, 1024, integrity)
                .unwrap()
                .remove(0);
            assert_eq!(part.lookup_table.flags, RESOURCE_METADATA);
            part.validate_lookup_destination().unwrap();
            for flags in [RESOURCE_COMPRESSED, RESOURCE_METADATA | RESOURCE_COMPRESSED] {
                part.lookup_table.flags = flags;
                assert_invalid_destination(&part, &mut file);
            }
        }
    }

    #[test]
    fn split_lookup_records_rejects_destination_flags() {
        assert_invalid_lookup_flags(split_fixture(&[(2, 10), (0, 20), (4, 30)]));
    }

    #[test]
    fn split_xml_bytes_rejects_lookup_destination_flags() {
        assert_invalid_lookup_flags(xml_fixture(&[42; 8]));
    }

    fn assert_invalid_integrity_destination(mutate: impl Fn(&mut WimSplitPart)) {
        for mut file in [split_fixture(&[(0, 40), (0, 40)]), xml_fixture(&[42; 8])] {
            let mut part = plan_wim_split_with_budget(&mut file, 1024, true)
                .unwrap()
                .remove(0);
            mutate(&mut part);
            assert_invalid_destination(&part, &mut file);
        }
    }

    #[test]
    fn split_integrity_destination_without_xml() {
        let mut file = split_fixture(&[(0, 40), (0, 40)]);
        let part = plan_wim_split_with_budget(&mut file, 1024, true)
            .unwrap()
            .remove(0);
        assert_eq!(part.xml, EMPTY_RESOURCE);
        assert_eq!(
            part.integrity.offset,
            part.lookup_table.offset + part.lookup_table.stored_size
        );
        let mut records = 0;
        part.visit_lookup_records(&mut file, |_, _| {
            records += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(records, 2);
        assert_eq!(file.stream_position().unwrap(), 17);
        part.visit_xml_bytes(&mut file, |_| panic!("unexpected XML"))
            .unwrap();
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn split_rejects_integrity_end_overflow() {
        let mut file = xml_fixture(&[42; 8]);
        let mut part = plan_wim_split_with_budget(&mut file, 1024, true)
            .unwrap()
            .remove(0);
        assert_eq!(part.integrity.stored_size, 32);
        assert_eq!(part.integrity.original_size, 32);
        assert_eq!(
            part.xml.offset,
            part.lookup_table.offset + part.lookup_table.stored_size
        );

        // Only the synthetic destination can exceed the header's 56-bit XML size field.
        part.size_bytes = u64::MAX;
        part.integrity.offset = u64::MAX - part.integrity.stored_size;
        part.xml.stored_size = part.integrity.offset - part.xml.offset;
        part.xml.original_size = part.xml.stored_size;
        part.validate_lookup_destination().unwrap();

        part.xml.stored_size += 1;
        part.xml.original_size += 1;
        part.integrity.offset += 1;
        assert_eq!(
            part.xml.offset.checked_add(part.xml.stored_size),
            Some(part.integrity.offset)
        );
        assert_eq!(
            part.integrity
                .offset
                .checked_add(part.integrity.stored_size),
            None
        );
        assert_eq!(
            part.validate_lookup_destination().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_invalid_destination(&part, &mut file);
    }

    #[test]
    fn split_rejects_integrity_destination_flags() {
        assert_invalid_integrity_destination(|part| part.integrity.flags = RESOURCE_METADATA);
    }

    #[test]
    fn split_rejects_integrity_destination_sizes() {
        assert_invalid_integrity_destination(|part| part.integrity.original_size += 1);
        assert_invalid_integrity_destination(|part| part.integrity.stored_size -= 1);
        for delta in [1, 20] {
            assert_invalid_integrity_destination(|part| {
                part.integrity.stored_size += delta;
                part.integrity.original_size += delta;
                part.size_bytes += delta;
            });
        }
    }

    #[test]
    fn split_rejects_integrity_destination_overflow() {
        assert_invalid_integrity_destination(|part| {
            part.integrity.stored_size = u64::MAX;
            part.integrity.original_size = u64::MAX;
            part.size_bytes = u64::MAX;
        });
        assert_invalid_integrity_destination(|part| {
            part.integrity.offset = u64::MAX;
            part.size_bytes = u64::MAX;
        });
    }

    #[test]
    fn split_rejects_integrity_destination_overlap() {
        assert_invalid_integrity_destination(|part| {
            part.integrity.offset -= 1;
            part.size_bytes -= 1;
        });
    }

    #[test]
    fn split_rejects_integrity_destination_gap() {
        assert_invalid_integrity_destination(|part| {
            part.integrity.offset += 1;
            part.size_bytes += 1;
        });
    }

    #[test]
    fn split_rejects_integrity_destination_trailing_gap() {
        assert_invalid_integrity_destination(|part| part.size_bytes += 1);
    }

    #[test]
    fn split_lookup_records_rejects_destination_overflow() {
        for integrity in [false, true] {
            let mut file = split_fixture(&[(0, 10), (0, 20)]);
            let mut part = plan_wim_split_with_budget(&mut file, 1024, integrity)
                .unwrap()
                .remove(0);
            part.resources[1].resource.stored_size =
                u64::MAX - part.resources[1].destination_offset;
            part.lookup_table.offset = u64::MAX;
            part.size_bytes = u64::MAX;
            if integrity {
                part.integrity.offset = u64::MAX;
            }
            assert_eq!(
                part.visit_lookup_records(&mut file, |_, _| panic!("unexpected record"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_lookup_records_rejects_invalid_indices() {
        let mut file = split_fixture(&[(0, 10), (0, 20)]);
        let parts = plan_wim_split(&mut file, 1024).unwrap();
        for index in [2, u64::MAX / 50 + 1, u64::MAX] {
            let mut part = parts[0].clone();
            part.resources[0].lookup_index = index;
            let result = part.visit_lookup_records(&mut file, |_, _| panic!("unexpected record"));
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_lookup_records_rejects_descriptor_mismatches() {
        let mut file = split_fixture(&[(4, 10), (0, 20)]);
        let parts = plan_wim_split(&mut file, 1024).unwrap();
        let original = parts[0].resources[0].resource;
        for resource in [
            WimResource {
                flags: 6,
                ..original
            },
            WimResource {
                stored_size: 9,
                ..original
            },
            WimResource {
                offset: original.offset + 1,
                ..original
            },
            WimResource {
                original_size: 11,
                ..original
            },
        ] {
            let mut part = parts[0].clone();
            part.resources[0].resource = resource;
            let result = part.visit_lookup_records(&mut file, |_, _| panic!("unexpected record"));
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_lookup_records_restores_cursor_on_read_and_visitor_errors() {
        let mut file = split_fixture(&[(0, 10), (0, 20)]);
        let parts = plan_wim_split(&mut file, 1024).unwrap();
        let part = &parts[0];
        let mut count = 0;
        let result = part.visit_lookup_records(&mut file, |_, _| {
            count += 1;
            Err(io::Error::other("visitor stopped"))
        });
        assert_eq!(result.unwrap_err().to_string(), "visitor stopped");
        assert_eq!(count, 1);
        assert_eq!(file.stream_position().unwrap(), 17);
        let mut source = ShortRead {
            readable_end: 208 + 100 - 1,
            source: file,
        };
        let mut count = 0;
        let result = part.visit_lookup_records(&mut source, |_, _| {
            count += 1;
            Ok(())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(count, 1);
        assert_eq!(source.stream_position().unwrap(), 17);
    }

    #[test]
    fn split_resource_bytes_reordered_payloads() {
        let mut file = split_fixture(&[(2, 10), (0, 20), (4, 30), (6, 40), (0, 0)]);
        for integrity in [false, true] {
            let parts = plan_wim_split_with_budget(&mut file, 1024, integrity).unwrap();
            let part = &parts[0];
            let lookup_order = part.resources.clone();
            for placement in &part.resources {
                file.seek(SeekFrom::Start(placement.resource.offset))
                    .unwrap();
                file.write_all(&vec![
                    placement.lookup_index as u8;
                    placement.resource.stored_size as usize
                ])
                .unwrap();
            }
            file.seek(SeekFrom::Start(17)).unwrap();
            let mut visits = Vec::new();
            part.visit_resource_bytes(&mut file, |placement, bytes| {
                visits.push((placement.lookup_index, bytes.to_vec()));
                Ok(())
            })
            .unwrap();
            assert_eq!(
                visits,
                [
                    (2, vec![2; 30]),
                    (1, vec![1; 20]),
                    (0, vec![0; 10]),
                    (3, vec![3; 40])
                ]
            );
            assert_eq!(part.resources, lookup_order);
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_resource_bytes_empty_payloads() {
        for records in [&[][..], &[(0, 0), (2, 0)][..]] {
            let mut file = split_fixture(records);
            let parts = plan_wim_split(&mut file, 1024).unwrap();
            parts[0]
                .visit_resource_bytes(&mut file, |_, _| panic!("unexpected bytes"))
                .unwrap();
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_resource_bytes_multiple_buffers() {
        let expected: Vec<u8> = (0..200_003).map(|i| (i % 251) as u8).collect();
        let mut file = split_fixture(&[(4, expected.len() as u64)]);
        let parts = plan_wim_split(&mut file, 300_000).unwrap();
        let placement = &parts[0].resources[0];
        file.seek(SeekFrom::Start(placement.resource.offset))
            .unwrap();
        file.write_all(&expected).unwrap();
        file.seek(SeekFrom::Start(17)).unwrap();
        let mut actual = Vec::new();
        let mut count = 0;
        parts[0]
            .visit_resource_bytes(&mut file, |resource, bytes| {
                assert_eq!(resource, placement);
                assert!(!bytes.is_empty());
                assert!(bytes.len() <= 64 * 1024);
                actual.extend_from_slice(bytes);
                count += 1;
                Ok(())
            })
            .unwrap();
        assert!(count > 1);
        assert_eq!(actual, expected);
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn split_resource_bytes_rejects_invalid_ranges_before_visiting() {
        let mut file = split_fixture(&[(0, 10), (2, 20)]);
        let parts = plan_wim_split(&mut file, 1024).unwrap();
        let length = file.metadata().unwrap().len();
        for offset in [207, length - 19, u64::MAX] {
            let mut part = parts[0].clone();
            part.resources[0].resource.offset = offset;
            let result = part.visit_resource_bytes(&mut file, |_, _| panic!("unexpected bytes"));
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(file.stream_position().unwrap(), 17);
        }
        let mut part = parts[0].clone();
        part.resources[0].destination_offset += 1;
        let result = part.visit_resource_bytes(&mut file, |_, _| panic!("unexpected bytes"));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(file.stream_position().unwrap(), 17);
        file.set_len(length - 1).unwrap();
        let result = parts[0].visit_resource_bytes(&mut file, |_, _| panic!("unexpected bytes"));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn split_resource_bytes_restores_cursor_on_read_and_visitor_errors() {
        let file = split_fixture(&[(0, 10), (2, 20)]);
        let mut source = ShortRead {
            readable_end: file.metadata().unwrap().len() - 1,
            source: file,
        };
        let parts = plan_wim_split(&mut source, 1024).unwrap();
        let part = &parts[0];
        let mut count = 0;
        let result = part.visit_resource_bytes(&mut source, |_, _| {
            count += 1;
            Ok(())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(count, 1);
        assert_eq!(source.stream_position().unwrap(), 17);
        count = 0;
        let result = part.visit_resource_bytes(&mut source, |_, _| {
            count += 1;
            Err(io::Error::other("visitor stopped"))
        });
        assert_eq!(result.unwrap_err().to_string(), "visitor stopped");
        assert_eq!(count, 1);
        assert_eq!(source.stream_position().unwrap(), 17);
    }

    fn xml_fixture(bytes: &[u8]) -> std::fs::File {
        let mut file = split_fixture(&[(0, 40), (0, 40)]);
        let offset = file.metadata().unwrap().len();
        let size = bytes.len() as u64;
        let mut descriptor = [0; 24];
        resource(&mut descriptor, 0, 6, size, offset, size * 2);
        file.seek(SeekFrom::Start(72)).unwrap();
        file.write_all(&descriptor).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(bytes).unwrap();
        file.seek(SeekFrom::Start(17)).unwrap();
        file
    }

    #[test]
    fn split_xml_bytes_absent() {
        for integrity in [false, true] {
            for mut file in [split_fixture(&[]), xml_fixture(&[])] {
                let parts = plan_wim_split_with_budget(&mut file, 1024, integrity).unwrap();
                assert_eq!(parts[0].xml, EMPTY_RESOURCE);
                parts[0]
                    .visit_xml_bytes(&mut file, |_| panic!("unexpected XML"))
                    .unwrap();
                assert_eq!(file.stream_position().unwrap(), 17);
                let mut part = parts[0].clone();
                part.xml.offset = 208;
                assert_eq!(
                    part.visit_xml_bytes(&mut file, |_| panic!("unexpected XML"))
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
                assert_eq!(file.stream_position().unwrap(), 17);
            }
        }
    }

    #[test]
    fn split_xml_bytes_without_lookup() {
        let mut file = split_fixture(&[]);
        let mut descriptor = [0; 24];
        resource(&mut descriptor, 0, 2, 8, 208, 8);
        file.seek(SeekFrom::Start(72)).unwrap();
        file.write_all(&descriptor).unwrap();
        file.seek(SeekFrom::Start(208)).unwrap();
        file.write_all(&[42; 8]).unwrap();
        file.seek(SeekFrom::Start(17)).unwrap();
        for integrity in [false, true] {
            let part = plan_wim_split_with_budget(&mut file, 1024, integrity)
                .unwrap()
                .remove(0);
            assert_eq!(part.lookup_table, EMPTY_RESOURCE);
            assert_eq!(part.xml.offset, 208);
            part.visit_lookup_records(&mut file, |_, _| panic!("unexpected record"))
                .unwrap();
            assert_eq!(file.stream_position().unwrap(), 17);
            let mut actual = Vec::new();
            part.visit_xml_bytes(&mut file, |bytes| {
                actual.extend_from_slice(bytes);
                Ok(())
            })
            .unwrap();
            assert_eq!(actual, [42; 8]);
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_xml_bytes_multiple_buffers() {
        let expected: Vec<u8> = (0..200_003).map(|i| (i % 251) as u8).collect();
        let mut file = xml_fixture(&expected);
        let source_xml = read_wim_header(&mut file).unwrap().xml;
        for integrity in [false, true] {
            let parts = plan_wim_split_with_budget(&mut file, 200_353, integrity).unwrap();
            assert_eq!(parts.len(), 2);
            for part in parts {
                assert_ne!(part.xml.offset, source_xml.offset);
                let mut actual = Vec::new();
                let mut chunks = 0;
                part.visit_xml_bytes(&mut file, |bytes| {
                    assert!(!bytes.is_empty());
                    assert!(bytes.len() <= 64 * 1024);
                    actual.extend_from_slice(bytes);
                    chunks += 1;
                    Ok(())
                })
                .unwrap();
                assert!(chunks > 1);
                assert_eq!(actual, expected);
                assert_eq!(file.stream_position().unwrap(), 17);
            }
        }
    }

    #[test]
    fn split_xml_bytes_rejects_invalid_ranges() {
        let mut file = xml_fixture(&[42; 8]);
        let part = plan_wim_split(&mut file, 1024).unwrap().remove(0);
        let length = file.metadata().unwrap().len();
        for offset in [207, length - 7, u64::MAX] {
            file.seek(SeekFrom::Start(80)).unwrap();
            file.write_all(&offset.to_le_bytes()).unwrap();
            file.seek(SeekFrom::Start(17)).unwrap();
            assert_eq!(
                part.visit_xml_bytes(&mut file, |_| panic!("unexpected XML"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_xml_bytes_rejects_descriptor_mismatches() {
        let mut file = xml_fixture(&[42; 8]);
        let part = plan_wim_split(&mut file, 1024).unwrap().remove(0);
        for xml in [
            EMPTY_RESOURCE,
            WimResource {
                flags: 2,
                ..part.xml
            },
            WimResource {
                stored_size: 7,
                ..part.xml
            },
            WimResource {
                original_size: 8,
                ..part.xml
            },
            WimResource {
                offset: 207,
                ..part.xml
            },
            WimResource {
                offset: part.size_bytes - 7,
                ..part.xml
            },
            WimResource {
                offset: u64::MAX,
                ..part.xml
            },
        ] {
            let invalid_part = WimSplitPart {
                xml,
                ..part.clone()
            };
            assert_eq!(
                invalid_part
                    .visit_xml_bytes(&mut file, |_| panic!("unexpected XML"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_xml_bytes_rejects_payload_overlap() {
        let mut file = xml_fixture(&[42; 8]);
        for integrity in [false, true] {
            let mut part = plan_wim_split_with_budget(&mut file, 1024, integrity)
                .unwrap()
                .remove(0);
            part.xml.offset = part.resources[0].destination_offset;
            assert_eq!(
                part.visit_xml_bytes(&mut file, |_| panic!("unexpected XML"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_xml_bytes_rejects_lookup_overlap() {
        let mut file = xml_fixture(&[42; 8]);
        for integrity in [false, true] {
            let mut part = plan_wim_split_with_budget(&mut file, 1024, integrity)
                .unwrap()
                .remove(0);
            part.xml.offset -= 1;
            assert_eq!(
                part.visit_xml_bytes(&mut file, |_| panic!("unexpected XML"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_xml_bytes_restores_cursor_on_read_and_visitor_errors() {
        let file = xml_fixture(&vec![42; 70_000]);
        let mut source = ShortRead {
            readable_end: file.metadata().unwrap().len() - 1,
            source: file,
        };
        let part = plan_wim_split(&mut source, 71_000).unwrap().remove(0);
        let mut count = 0;
        let result = part.visit_xml_bytes(&mut source, |_| {
            count += 1;
            Ok(())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(count, 1);
        assert_eq!(source.stream_position().unwrap(), 17);
        count = 0;
        let result = part.visit_xml_bytes(&mut source, |_| {
            count += 1;
            Err(io::Error::other("visitor stopped"))
        });
        assert_eq!(result.unwrap_err().to_string(), "visitor stopped");
        assert_eq!(count, 1);
        assert_eq!(source.stream_position().unwrap(), 17);
    }

    #[test]
    fn split_resource_iterator_empty_parts() {
        let mut file = split_fixture(&[]);
        for xml_size in [0, 8] {
            if xml_size != 0 {
                let mut descriptor = [0; 24];
                resource(&mut descriptor, 0, 2, xml_size, 208, xml_size);
                file.seek(SeekFrom::Start(72)).unwrap();
                file.write_all(&descriptor).unwrap();
                file.set_len(208 + xml_size).unwrap();
            }
            for integrity in [false, true] {
                let parts = plan_wim_split_with_budget(&mut file, 1024, integrity).unwrap();
                let part = &parts[0];
                assert_eq!(part.resources_in_destination_order().unwrap().len(), 0);
                let mut invalid = part.clone();
                invalid.xml = WimResource {
                    offset: 209,
                    stored_size: 1,
                    original_size: 1,
                    flags: 2,
                };
                assert_eq!(
                    invalid
                        .resources_in_destination_order()
                        .err()
                        .unwrap()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
            }
        }
    }

    #[test]
    fn split_resource_iterator_rejects_malformed_ranges() {
        let mut file = split_fixture(&[(0, 10), (2, 20)]);
        let parts = plan_wim_split(&mut file, 1024).unwrap();
        let part = &parts[0];
        for (index, offset) in [(1, 207), (1, 209), (0, 217), (0, 219), (0, u64::MAX)] {
            let mut invalid = part.clone();
            invalid.resources[index].destination_offset = offset;
            assert_eq!(
                invalid
                    .resources_in_destination_order()
                    .err()
                    .unwrap()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
        for lookup_offset in [237, 239] {
            let mut invalid = part.clone();
            invalid.lookup_table.offset = lookup_offset;
            assert_eq!(
                invalid
                    .resources_in_destination_order()
                    .err()
                    .unwrap()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
        let mut invalid = part.clone();
        invalid.xml = WimResource {
            offset: 237,
            stored_size: 1,
            original_size: 1,
            flags: 2,
        };
        assert_eq!(
            invalid
                .resources_in_destination_order()
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let mut invalid = part.clone();
        invalid.resources[1].resource.stored_size = u64::MAX;
        assert_eq!(
            invalid
                .resources_in_destination_order()
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let mut invalid = part.clone();
        invalid.lookup_table = EMPTY_RESOURCE;
        assert_eq!(
            invalid
                .resources_in_destination_order()
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn split_part_numbering() {
        for integrity in [false, true] {
            let extra = if integrity { 32 } else { 0 };
            let mut file = split_fixture(&[(0, 1); 3]);
            for (limit, count) in [(361 + extra, 1u16), (259 + extra, 3)] {
                let parts = plan_wim_split_with_budget(&mut file, limit, integrity).unwrap();
                assert_eq!(parts.len(), usize::from(count));
                for (part, number) in parts.iter().zip(1..=count) {
                    assert_eq!(part.part_number, number);
                    assert_eq!(part.total_parts, count);
                    assert_eq!(part.size_bytes, limit);
                }
                assert_eq!(parts[0].install_filename().unwrap(), "install.swm");
                if count > 1 {
                    assert_eq!(parts[1].install_filename().unwrap(), "install2.swm");
                }
                assert_eq!(file.stream_position().unwrap(), 17);
            }
        }
    }

    #[test]
    fn split_part_numbering_boundary() {
        let mut records = vec![(0, 1); usize::from(u16::MAX)];
        let mut file = split_fixture(&records);
        records.push((0, 1));
        let mut overflow = split_fixture(&records);
        for integrity in [false, true] {
            let limit = if integrity { 291 } else { 259 };
            let parts = plan_wim_split_with_budget(&mut file, limit, integrity).unwrap();
            assert_eq!(parts.len(), usize::from(u16::MAX));
            for (part, number) in parts.iter().zip(1..=u16::MAX) {
                assert_eq!(part.part_number, number);
                assert_eq!(part.total_parts, u16::MAX);
                assert_eq!(part.size_bytes, limit);
                assert_eq!(part.resources.len(), 1);
            }
            assert_eq!(file.stream_position().unwrap(), 17);
            assert_eq!(parts[9].install_filename().unwrap(), "install10.swm");
            assert_eq!(
                parts.last().unwrap().install_filename().unwrap(),
                "install65535.swm"
            );
            let error = plan_wim_split_with_budget(&mut overflow, limit, integrity).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "too many WIM parts");
            assert_eq!(overflow.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_part_filename_rejects_invalid_numbers() {
        let mut file = split_fixture(&[(0, 1)]);
        let mut part = plan_wim_split(&mut file, 259).unwrap().remove(0);
        for (number, total) in [(0, 1), (2, 1), (1, 0), (0, 0), (u16::MAX, u16::MAX - 1)] {
            part.part_number = number;
            part.total_parts = total;
            assert_eq!(
                part.install_filename().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn split_exact_fit_and_one_byte_overflow() {
        let mut file = split_fixture(&[(0, 20), (2, 10)]);
        let parts = plan_wim_split(&mut file, 338).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].size_bytes, 338);
        assert_eq!(
            parts[0]
                .resources
                .iter()
                .map(|r| r.lookup_index)
                .collect::<Vec<_>>(),
            [1, 0]
        );
        let parts = plan_wim_split(&mut file, 337).unwrap();
        assert_eq!(
            parts.iter().map(|p| p.size_bytes).collect::<Vec<_>>(),
            [268, 278]
        );
        assert_eq!(parts[0].resources[0].resource.stored_size, 10);
        assert_eq!(parts[1].resources[0].resource.stored_size, 20);
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn split_multiple_parts_preserve_whole_resources() {
        let mut file = split_fixture(&[(0, 40), (0, 40), (2, 30), (0, 40), (2, 10)]);
        let parts = plan_wim_split(&mut file, 348).unwrap();
        assert_eq!(
            parts.iter().map(|p| p.size_bytes).collect::<Vec<_>>(),
            [348, 298, 298, 298]
        );
        assert_eq!(
            parts[0]
                .resources
                .iter()
                .map(|r| r.lookup_index)
                .collect::<Vec<_>>(),
            [2, 4]
        );
        for (part, index) in parts[1..].iter().zip([0, 1, 3]) {
            assert_eq!(part.resources.len(), 1);
            assert_eq!(part.resources[0].lookup_index, index);
            assert_eq!(part.resources[0].resource.stored_size, 40);
        }
    }

    #[test]
    fn split_rejects_metadata_overflow_and_oversized_resource() {
        for (records, limit) in [
            (&[(2, 20), (2, 20)][..], 347),
            (&[(0, 41)][..], 298),
            (&[][..], 207),
        ] {
            let mut file = split_fixture(records);
            assert_eq!(
                plan_wim_split(&mut file, limit).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_rejects_malformed_lookup_and_restores_cursor() {
        let mut bytes = lookup_fixture();
        resource(&mut bytes, 2078, 4, 8, 2121, 32);
        let mut file = fixture(&bytes, 2128);
        assert_eq!(
            plan_wim_split(&mut file, 1024).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn split_accounts_for_xml_in_each_part() {
        let mut bytes = lookup_fixture();
        resource(&mut bytes, 96, 2, 12, 256, 12);
        let mut file = fixture(&bytes, 2128);
        let parts = plan_wim_split(&mut file, 278).unwrap();
        assert_eq!(
            parts.iter().map(|p| p.size_bytes).collect::<Vec<_>>(),
            [278, 274]
        );
    }

    #[test]
    fn split_plans_header_flags_for_every_part() {
        for (source_flags, split_flags) in [(0x80u32, 0x88), (0x0004_0082, 0x0004_008a)] {
            let mut file = split_fixture(&[(2, 10), (0, 20), (0, 30)]);
            file.seek(SeekFrom::Start(16)).unwrap();
            file.write_all(&source_flags.to_le_bytes()).unwrap();
            let parts = plan_wim_split(&mut file, 418).unwrap();
            assert_eq!(parts.len(), 1);
            assert_eq!(parts[0].flags, source_flags);

            let parts = plan_wim_split(&mut file, 288).unwrap();
            assert_eq!(parts.len(), 3);
            for part in &parts {
                assert_eq!(part.flags, split_flags);
            }
        }
    }

    #[test]
    fn split_clears_boot_fields_in_all_multipart_headers() {
        let mut bytes = lookup_fixture();
        bytes[120..124].copy_from_slice(&1u32.to_le_bytes());
        resource(&mut bytes, 96, 2, 12, 256, 12);
        let mut file = fixture(&bytes, 2128);
        let parts = plan_wim_split(&mut file, 278).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0].resources[0].resource,
            read_wim_header(&mut file).unwrap().boot_metadata
        );
        for part in &parts {
            assert_eq!(part.boot_index, 0);
            assert_eq!(part.boot_metadata, EMPTY_RESOURCE);
        }
    }

    #[test]
    fn split_layout_exact_fit_and_multiple_parts() {
        let bytes = integrity_fixture(32, 1, 1920, 32);
        let mut file = fixture(&bytes, bytes.len() as u64);
        // Match the boot metadata record, retaining the XML and integrity resources.
        file.seek(SeekFrom::Start(96)).unwrap();
        let mut descriptor = [0; 24];
        resource(&mut descriptor, 0, 2, 12, 256, 12);
        file.write_all(&descriptor).unwrap();
        let parts = plan_wim_split(&mut file, 336).unwrap();
        assert_eq!(parts.len(), 1);
        let part = &parts[0];
        assert_eq!(part.size_bytes, 336);
        assert_eq!(part.resources[0].destination_offset, 216);
        assert_eq!(part.resources[1].destination_offset, 208);
        assert_eq!(part.resources[1].resource.offset, 306);
        assert_eq!(
            part.lookup_table,
            WimResource {
                flags: 2,
                stored_size: 100,
                offset: 228,
                original_size: 100
            }
        );
        assert_eq!(
            part.xml,
            WimResource {
                flags: 4,
                stored_size: 8,
                offset: 328,
                original_size: 32
            }
        );
        assert_eq!(
            part.boot_metadata,
            WimResource {
                flags: 2,
                stored_size: 12,
                offset: 216,
                original_size: 12
            }
        );
        assert_eq!(part.boot_index, 2);
        assert_eq!(part.integrity, EMPTY_RESOURCE);

        let parts = plan_wim_split(&mut file, 335).unwrap();
        assert_eq!(parts.len(), 2);
        for (part, (size, lookup_offset, xml_offset)) in
            parts.iter().zip([(278, 220, 270), (274, 216, 266)])
        {
            assert_eq!(part.size_bytes, size);
            assert_eq!(part.resources[0].destination_offset, 208);
            assert_eq!(part.lookup_table.offset, lookup_offset);
            assert_eq!(part.lookup_table.stored_size, 50);
            assert_eq!(part.xml.offset, xml_offset);
            assert_eq!(part.xml.offset + part.xml.stored_size, part.size_bytes);
            assert_eq!(part.integrity, EMPTY_RESOURCE);
        }
        assert_eq!(parts[0].boot_metadata, EMPTY_RESOURCE);
        assert_eq!(parts[0].boot_index, 0);
        assert_eq!(parts[1].boot_metadata, EMPTY_RESOURCE);
        assert_eq!(parts[1].boot_index, 0);
    }

    fn integrity_fixture(length: u32, count: u32, chunk: u32, stored_size: usize) -> Vec<u8> {
        let mut bytes = lookup_fixture();
        let offset = bytes.len();
        resource(
            &mut bytes,
            124,
            0,
            stored_size as u64,
            offset as u64,
            stored_size as u64,
        );
        bytes.extend_from_slice(&length.to_le_bytes());
        bytes.extend_from_slice(&count.to_le_bytes());
        bytes.extend_from_slice(&chunk.to_le_bytes());
        bytes.resize(offset + stored_size, 0x42);
        bytes
    }

    fn check_integrity(bytes: &[u8], valid: bool) {
        let mut file = fixture(bytes, bytes.len() as u64);
        let result = validate_wim_integrity_table(&mut file);
        if valid {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
        assert_eq!(file.stream_position().unwrap(), 17);
        file.rewind().unwrap();
        let mut actual = Vec::new();
        file.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, bytes);
    }

    #[test]
    fn visits_absent_and_empty_integrity_tables() {
        let mut absent = lookup_fixture();
        absent[124..148].fill(0);
        let mut empty = header().to_vec();
        empty[44..148].fill(0);
        resource(&mut empty, 124, 0, 12, 208, 12);
        empty.extend_from_slice(&12u32.to_le_bytes());
        empty.extend_from_slice(&0u32.to_le_bytes());
        empty.extend_from_slice(&960u32.to_le_bytes());

        for bytes in [absent, empty] {
            let mut file = fixture(&bytes, bytes.len() as u64);
            visit_wim_integrity_digests(&mut file, |_, _| panic!("unexpected digest")).unwrap();
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn visits_distinct_integrity_digests_in_chunk_order() {
        for chunk in [960, 1000] {
            let mut bytes = integrity_fixture(52, 2, chunk, 52);
            bytes[2140..2160].fill(0x11);
            bytes[2160..2180].fill(0x22);
            let mut file = fixture(&bytes, bytes.len() as u64);
            let mut pairs = Vec::new();
            visit_wim_integrity_digests(&mut file, |range, digest| {
                pairs.push((range, digest));
                Ok(())
            })
            .unwrap();
            assert_eq!(
                pairs,
                vec![
                    (208..208 + u64::from(chunk), [0x11; 20]),
                    (208 + u64::from(chunk)..2128, [0x22; 20])
                ]
            );
            assert_eq!(file.stream_position().unwrap(), 17);
            file.rewind().unwrap();
            let mut actual = Vec::new();
            file.read_to_end(&mut actual).unwrap();
            assert_eq!(actual, bytes);
        }
    }

    #[test]
    fn rejects_malformed_integrity_counts_before_visiting() {
        for count in [0, 1, 3, u32::MAX] {
            let bytes = integrity_fixture(52, count, 960, 52);
            let mut file = fixture(&bytes, bytes.len() as u64);
            let result = visit_wim_integrity_digests(&mut file, |_, _| panic!("unexpected digest"));
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    struct ShortRead {
        source: std::fs::File,
        readable_end: u64,
    }

    impl Read for ShortRead {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let remaining = self
                .readable_end
                .saturating_sub(self.source.stream_position()?);
            let size = remaining.min(buf.len() as u64) as usize;
            self.source.read(&mut buf[..size])
        }
    }

    impl Seek for ShortRead {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.source.seek(position)
        }
    }

    #[test]
    fn rejects_truncated_integrity_digest_reads() {
        let bytes = integrity_fixture(52, 2, 960, 52);
        for (readable_end, expected_count) in [(2159, 0), (2179, 1)] {
            let mut source = ShortRead {
                source: fixture(&bytes, bytes.len() as u64),
                readable_end,
            };
            assert!(validate_wim_integrity_table(&mut source).is_ok());
            let mut count = 0;
            let result = visit_wim_integrity_digests(&mut source, |_, _| {
                count += 1;
                Ok(())
            });
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            assert_eq!(count, expected_count);
            assert_eq!(source.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn restores_position_after_integrity_visitor_error() {
        let bytes = integrity_fixture(52, 2, 960, 52);
        let mut file = fixture(&bytes, bytes.len() as u64);
        let result =
            visit_wim_integrity_digests(&mut file, |_, _| Err(io::Error::other("visitor stopped")));
        assert_eq!(result.unwrap_err().to_string(), "visitor stopped");
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn sizes_integrity_tables() {
        let chunk = 10 * 1024 * 1024;
        for (covered, length) in [
            (0, 12),
            (1, 32),
            (u64::from(chunk), 32),
            (u64::from(chunk) + 1, 52),
            (5 * u64::from(chunk), 112),
        ] {
            assert_eq!(integrity_table_size(covered, chunk).unwrap(), length);
        }
    }

    #[test]
    fn rejects_invalid_integrity_table_sizes() {
        let max_count = u64::from((u32::MAX - 12) / 20);
        assert_eq!(integrity_table_size(max_count, 1).unwrap(), 4_294_967_292);
        for (covered, chunk) in [(0, 0), (max_count + 1, 1), (u64::MAX, 1), (u64::MAX, 2)] {
            assert_eq!(
                integrity_table_size(covered, chunk).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn integrity_chunks_cover_only_through_lookup_end() {
        let mut file = split_fixture(&[(0, 20), (2, 10)]);
        let mut xml = [0; 24];
        resource(&mut xml, 0, 2, 8, 308, 8);
        file.seek(SeekFrom::Start(72)).unwrap();
        file.write_all(&xml).unwrap();
        let parts = plan_wim_split_with_integrity(&mut file, 1000).unwrap();
        let part = &parts[0];
        assert_eq!(part.xml.offset, 338);
        assert_eq!(part.integrity.offset, 346);
        for (chunk_size, expected) in [
            (130, std::iter::once(208..338).collect()),
            (65, vec![208..273, 273..338]),
            (60, vec![208..268, 268..328, 328..338]),
            (131, std::iter::once(208..338).collect()),
        ] {
            let chunks = wim_integrity_chunks(part.lookup_table, chunk_size).unwrap();
            assert_eq!(
                chunks.len() as u32,
                (integrity_table_size(130, chunk_size).unwrap() - 12) / 20
            );
            assert_eq!(chunks.collect::<Vec<_>>(), expected);
        }
        let mut chunks = wim_integrity_chunks(EMPTY_RESOURCE, 1).unwrap();
        assert_eq!(chunks.len(), 0);
        assert_eq!(chunks.next(), None);
        assert_eq!(integrity_table_size(0, 1).unwrap(), 12);
        assert!(wim_integrity_chunks(EMPTY_RESOURCE, 0).is_err());
    }

    #[test]
    fn rejects_invalid_integrity_chunks() {
        for (offset, stored_size, chunk_size) in [
            (208, 0, 0),
            (208, 1, 0),
            (207, 0, 1),
            (u64::MAX, 1, 1),
            (208, u64::from((u32::MAX - 12) / 20) + 1, 1),
        ] {
            let lookup = WimResource {
                offset,
                stored_size,
                ..EMPTY_RESOURCE
            };
            assert_eq!(
                wim_integrity_chunks(lookup, chunk_size)
                    .err()
                    .unwrap()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
        let count = (u32::MAX - 12) / 20;
        let lookup = WimResource {
            offset: 208,
            stored_size: u64::from(count),
            ..EMPTY_RESOURCE
        };
        let mut chunks = wim_integrity_chunks(lookup, 1).unwrap();
        assert_eq!(chunks.len(), count as usize);
        assert_eq!(chunks.next(), Some(208..209));
        assert_eq!(
            chunks.nth(count as usize - 2),
            Some(207 + u64::from(count)..208 + u64::from(count))
        );
        assert_eq!(chunks.next(), None);
    }

    #[test]
    fn validates_optional_integrity_tables() {
        let mut absent = lookup_fixture();
        absent[124..148].fill(0);
        check_integrity(&absent, true);
        // The covered range is 1920 bytes, ending at the lookup table end.
        for (count, chunk) in [(1, 1920), (2, 960), (3, 959)] {
            let length = 12 + 20 * count;
            let bytes = integrity_fixture(length, count, chunk, length as usize);
            check_integrity(&bytes, true);
        }
        let mut bytes = integrity_fixture(52, 2, 960, 52);
        // Padding before the integrity table is outside the covered range.
        bytes.splice(2128..2128, [0; 100]);
        resource(&mut bytes, 124, 0, 52, 2228, 52);
        check_integrity(&bytes, true);
    }

    #[test]
    fn validates_empty_part_with_integrity_table() {
        let mut bytes = header().to_vec();
        bytes[44..148].fill(0);
        resource(&mut bytes, 124, 0, 12, 208, 12);
        bytes.extend_from_slice(&12u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&INTEGRITY_CHUNK_SIZE.to_le_bytes());
        check_integrity(&bytes, true);

        let mut file = fixture(&bytes, 220);
        let parts = plan_wim_split_with_integrity(&mut file, 220).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].size_bytes, 220);
        assert_eq!(parts[0].lookup_table, EMPTY_RESOURCE);
        assert_eq!(
            parts[0].integrity,
            read_wim_header(&mut file).unwrap().integrity
        );
        assert_eq!(file.stream_position().unwrap(), 17);
        assert_eq!(
            plan_wim_split_with_integrity(&mut file, 219)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(file.stream_position().unwrap(), 17);
        file.rewind().unwrap();
        let mut actual = Vec::new();
        file.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, bytes);

        for count in [1u32, u32::MAX] {
            let mut malformed = bytes.clone();
            malformed[212..216].copy_from_slice(&count.to_le_bytes());
            check_integrity(&malformed, false);
        }
        for offset in [207, 209] {
            let mut malformed = bytes.clone();
            resource(&mut malformed, 48, 2, 0, offset, 0);
            check_integrity(&malformed, false);
        }
    }

    #[test]
    fn integrity_table_must_start_at_or_after_lookup_end() {
        for (offset, valid) in [
            (1000, false),
            (2028, false),
            (2127, false),
            (2128, true),
            (2129, true),
        ] {
            let mut bytes = integrity_fixture(32, 1, 1920, 32);
            bytes.resize(2161, 0);
            bytes.copy_within(2128..2160, offset);
            resource(&mut bytes, 124, 0, 32, offset as u64, 32);
            check_integrity(&bytes, valid);
        }
    }

    #[test]
    fn rejects_malformed_integrity_tables() {
        for (length, count, chunk, stored) in [
            (12, 0, 1920, 11),
            (32, 1, 0, 32),
            (12, 0, 1920, 12),
            (32, 1, 960, 32),
            (52, 2, 1920, 52),
            (32, 1, 1920, 31),
            (32, 1, 1920, 33),
            (52, 1, 1920, 52),
            (32, 2, 1920, 32),
            (32, u32::MAX, 1920, 32),
            (32, u32::MAX, 1, 32),
        ] {
            check_integrity(&integrity_fixture(length, count, chunk, stored), false);
        }
        let mut bytes = integrity_fixture(32, 1, 1920, 32);
        resource(&mut bytes, 124, 0, 32, u64::MAX - 15, 32);
        check_integrity(&bytes, false);
        let mut bytes = integrity_fixture(32, 1, 1920, 32);
        resource(&mut bytes, 124, 4, 32, 2128, 52);
        check_integrity(&bytes, false);
        let mut bytes = integrity_fixture(32, 1, 1920, 32);
        bytes.pop();
        check_integrity(&bytes, false);
    }

    fn reject_split_integrity(bytes: &mut [u8]) {
        resource(bytes, 96, 2, 12, 256, 12);
        let mut file = fixture(bytes, bytes.len() as u64);
        assert_eq!(
            plan_wim_split(&mut file, 336).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(file.stream_position().unwrap(), 17);
        file.rewind().unwrap();
        let mut actual = Vec::new();
        file.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, bytes);
    }

    #[test]
    fn split_rejects_early_integrity_offsets() {
        for offset in [1000, 1996, 2028, 2127] {
            let mut bytes = integrity_fixture(32, 1, 1920, 32);
            if offset < 2028 {
                bytes.copy_within(2128..2160, offset);
            }
            resource(&mut bytes, 124, 0, 32, offset as u64, 32);
            reject_split_integrity(&mut bytes);
        }
    }

    #[test]
    fn split_rejects_zero_integrity_chunk_size() {
        reject_split_integrity(&mut integrity_fixture(32, 1, 0, 32));
    }

    #[test]
    fn split_rejects_mismatched_integrity_digest_counts() {
        reject_split_integrity(&mut integrity_fixture(32, 1, 960, 32));
        reject_split_integrity(&mut integrity_fixture(52, 2, 1920, 52));
    }

    #[test]
    fn split_layout_omits_optional_integrity_table() {
        let mut absent = lookup_fixture();
        absent[96..148].fill(0);
        let mut intact = absent.clone();
        let table_offset = intact.len();
        resource(&mut intact, 124, 0, 32, table_offset as u64, 32);
        intact.extend_from_slice(&32u32.to_le_bytes());
        intact.extend_from_slice(&1u32.to_le_bytes());
        intact.extend_from_slice(&10_485_760u32.to_le_bytes());
        // SHA-1 of the fixture bytes from the header end through the lookup table.
        intact.extend_from_slice(&[
            0x16, 0x07, 0xaf, 0xdf, 0xfe, 0x0a, 0xdc, 0xee, 0xb6, 0xe5, 0xad, 0x7b, 0x98, 0xea,
            0xb2, 0xdd, 0x4f, 0x6d, 0xcb, 0x8e,
        ]);
        let mut corrupt = intact.clone();
        corrupt[table_offset + 12] ^= 1;

        for (limit, sizes) in [(336, vec![336]), (335, vec![278, 274])] {
            let mut file = fixture(&absent, absent.len() as u64);
            let expected = plan_wim_split(&mut file, limit).unwrap();
            assert_eq!(
                expected
                    .iter()
                    .map(|part| part.size_bytes)
                    .collect::<Vec<_>>(),
                sizes
            );
            for part in &expected {
                assert_eq!(part.integrity, EMPTY_RESOURCE);
                assert_eq!(part.xml.offset + part.xml.stored_size, part.size_bytes);
            }

            for bytes in [&absent, &intact, &corrupt] {
                let mut file = fixture(bytes, bytes.len() as u64);
                assert_eq!(plan_wim_split(&mut file, limit).unwrap(), expected);
                assert_eq!(file.stream_position().unwrap(), 17);
                assert_eq!(
                    plan_wim_split(&mut file, 277).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
                assert_eq!(file.stream_position().unwrap(), 17);
                file.rewind().unwrap();
                let mut actual = Vec::new();
                file.read_to_end(&mut actual).unwrap();
                assert_eq!(&actual, bytes);
            }
        }
    }

    #[test]
    fn split_integrity_budget_exact_fit_and_repartition() {
        let mut absent = lookup_fixture();
        absent[96..148].fill(0);
        let mut intact = integrity_fixture(32, 1, 1920, 32);
        intact[96..124].fill(0);
        for bytes in [&absent, &intact] {
            let mut file = fixture(bytes, bytes.len() as u64);
            for (limit, sizes) in [
                (368, vec![368]),
                (367, vec![310, 306]),
                (310, vec![310, 306]),
            ] {
                let parts = plan_wim_split_with_integrity(&mut file, limit).unwrap();
                assert_eq!(
                    parts.iter().map(|p| p.size_bytes).collect::<Vec<_>>(),
                    sizes
                );
                for part in parts {
                    assert!(part.size_bytes <= limit);
                    assert_eq!(
                        part.integrity,
                        WimResource {
                            flags: 0,
                            stored_size: 32,
                            original_size: 32,
                            offset: part.xml.offset + part.xml.stored_size,
                        }
                    );
                    assert_eq!(part.integrity.offset + 32, part.size_bytes);
                }
                assert_eq!(file.stream_position().unwrap(), 17);
            }
            assert_eq!(
                plan_wim_split_with_integrity(&mut file, 309)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(file.stream_position().unwrap(), 17);
            file.rewind().unwrap();
            let mut actual = Vec::new();
            file.read_to_end(&mut actual).unwrap();
            assert_eq!(&actual, bytes);
        }
    }

    #[test]
    fn split_integrity_budget_chunk_boundaries() {
        let chunk = 10 * 1024 * 1024u64;
        for (covered, integrity_size) in [
            (chunk - 1, 32),
            (chunk, 32),
            (chunk + 1, 52),
            (2 * chunk, 52),
            (2 * chunk + 1, 72),
        ] {
            let mut file = split_fixture(&[(0, covered - 101), (0, 1)]);
            // XML follows lookup and must not add to digest coverage.
            let mut xml = [0; 24];
            resource(&mut xml, 0, 2, 8, 308, 8);
            file.seek(SeekFrom::Start(72)).unwrap();
            file.write_all(&xml).unwrap();
            file.seek(SeekFrom::Start(17)).unwrap();
            let limit = 208 + covered + 8 + integrity_size;
            let parts = plan_wim_split_with_integrity(&mut file, limit).unwrap();
            assert_eq!(parts.len(), 1);
            assert_eq!(parts[0].size_bytes, limit);
            assert_eq!(parts[0].integrity.stored_size, integrity_size);
            let chunks = wim_integrity_chunks(parts[0].lookup_table, INTEGRITY_CHUNK_SIZE).unwrap();
            assert_eq!(12 + 20 * chunks.len() as u64, integrity_size);
            assert_eq!(parts[0].integrity.offset, 208 + covered + 8);
            assert_eq!(
                parts[0].lookup_table.offset + parts[0].lookup_table.stored_size,
                208 + covered
            );
            let parts = plan_wim_split_with_integrity(&mut file, limit - 1).unwrap();
            assert_eq!(parts.len(), 2);
            assert!(parts.iter().all(|p| p.size_bytes < limit));
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_integrity_budget_empty_and_impossible_caps() {
        let mut file = split_fixture(&[]);
        let parts = plan_wim_split_with_integrity(&mut file, 220).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].size_bytes, 220);
        assert_eq!(
            parts[0].integrity,
            WimResource {
                flags: 0,
                stored_size: 12,
                original_size: 12,
                offset: 208
            }
        );
        for (records, limit) in [
            (&[][..], 219),
            (&[(0, 10)][..], 299),
            (&[(2, 10), (2, 10)][..], 359),
        ] {
            let mut file = split_fixture(records);
            assert_eq!(
                plan_wim_split_with_integrity(&mut file, limit)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    #[test]
    fn split_layout_absent_metadata_and_empty_part() {
        let mut file = split_fixture(&[]);
        let parts = plan_wim_split(&mut file, 208).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].size_bytes, 208);
        assert_eq!(parts[0].lookup_table, EMPTY_RESOURCE);
        assert_eq!(parts[0].xml, EMPTY_RESOURCE);
        assert_eq!(parts[0].boot_metadata, EMPTY_RESOURCE);
        assert_eq!(parts[0].boot_index, 0);
        assert_eq!(parts[0].integrity, EMPTY_RESOURCE);

        let mut file = split_fixture(&[(0, 0), (0, 10)]);
        let parts = plan_wim_split(&mut file, 268).unwrap();
        assert_eq!(parts.len(), 2);
        for part in &parts {
            assert_eq!(part.resources[0].destination_offset, 208);
            assert_eq!(part.boot_metadata, EMPTY_RESOURCE);
            assert_eq!(part.boot_index, 0);
            assert_eq!(part.lookup_table.offset + 50, part.size_bytes);
        }
    }

    #[test]
    fn split_layout_rejects_arithmetic_overflow_and_budget_mismatch() {
        let mut file = split_fixture(&[(0, 1)]);
        let header = read_wim_header(&mut file).unwrap();
        let mut resources = vec![WimResourcePlacement {
            lookup_index: 0,
            resource: WimResource {
                stored_size: u64::MAX,
                ..EMPTY_RESOURCE
            },
            destination_offset: 0,
        }];
        assert!(layout_part(&header, resources.clone(), u64::MAX, 1, 1, u64::MAX, false).is_err());
        resources[0].resource.stored_size = 1;
        assert!(layout_part(&header, resources.clone(), 258, 1, 1, 259, false).is_err());
        assert!(layout_part(&header, resources, 259, 1, 1, 258, false).is_err());
    }

    #[test]
    fn split_bounds_total_placements() {
        let count = 1_000_000;
        let mut records = vec![(0, 1); count];
        records[..count / 2].fill((2, 1));
        let mut file = split_fixture(&records);
        let parts = plan_wim_split(&mut file, 208 + 51 * 500_000).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].resources.len(), count / 2);
        assert_eq!(parts[1].resources.len(), count / 2);
        assert_eq!(
            parts[1].resources.last().unwrap().lookup_index,
            count as u64 - 1
        );
        assert_eq!(file.stream_position().unwrap(), 17);
        records.push((0, 1));
        let mut file = split_fixture(&records);
        assert_eq!(
            plan_wim_split(&mut file, u64::MAX).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn split_rejects_excessive_record_count_before_reading_records() {
        let mut bytes = header();
        bytes[72..148].fill(0);
        let table_size = 50 * 1_000_001;
        resource(&mut bytes, 48, 2, table_size, 208, table_size);
        let mut file = fixture(&bytes, 208 + table_size);
        let error = plan_wim_split(&mut file, u64::MAX).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "too many WIM resource placements");
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn split_rejects_missing_or_mismatched_boot_metadata() {
        for (flags, stored, offset, original) in [
            (2, 12, 232, 12),
            (2, 11, 256, 11),
            (6, 12, 256, 12),
            (2, 12, 256, 24),
            (0, 12, 256, 12),
            (0, 0, 0, 0),
        ] {
            let mut bytes = lookup_fixture();
            resource(&mut bytes, 96, flags, stored, offset, original);
            let mut file = fixture(&bytes, 2128);
            assert_eq!(
                plan_wim_split(&mut file, 1024).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(file.stream_position().unwrap(), 17);
        }

        let mut bytes = lookup_fixture();
        resource(&mut bytes, 96, 0, 12, 256, 12);
        resource(&mut bytes, 2028, 0, 12, 256, 12);
        bytes[120..124].fill(0);
        let mut file = fixture(&bytes, 2128);
        assert_eq!(
            plan_wim_split(&mut file, 1024).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn split_accepts_matching_boot_metadata() {
        for (flags, original) in [(2, 12), (6, 24)] {
            let mut bytes = lookup_fixture();
            resource(&mut bytes, 96, flags, 12, 256, original);
            resource(&mut bytes, 2028, flags, 12, 256, original);
            let mut file = fixture(&bytes, 2128);
            let parts = plan_wim_split(&mut file, 278).unwrap();
            assert_eq!(parts.len(), 2);
            assert_eq!(parts[0].resources[0].lookup_index, 0);
            assert_eq!(
                parts[0].resources[0].resource,
                read_wim_header(&mut file).unwrap().boot_metadata
            );
            assert_eq!(file.stream_position().unwrap(), 17);
        }
    }

    fn lookup_extents() -> crate::IsoFileExtents {
        crate::IsoFileExtents {
            extents: [(4096, 2048), (8192, 80)]
                .into_iter()
                .map(|(offset_bytes, size_bytes)| crate::IsoEntry {
                    name: "INSTALL.WIM".into(),
                    offset_bytes,
                    size_bytes,
                    is_dir: false,
                })
                .collect(),
            size_bytes: 2128,
        }
    }

    fn extent_fixture(bytes: &[u8]) -> std::fs::File {
        let mut file = fixture(&[], 8272);
        file.seek(SeekFrom::Start(4096)).unwrap();
        file.write_all(&bytes[..2048]).unwrap();
        file.seek(SeekFrom::Start(8192)).unwrap();
        file.write_all(&bytes[2048..]).unwrap();
        file
    }

    #[test]
    fn validates_lookup_records_across_iso_extents() {
        let bytes = lookup_fixture();
        let mut file = extent_fixture(&bytes);
        let extents = lookup_extents();
        let mut reader = extents.reader(&mut file).unwrap();
        reader.seek(SeekFrom::Start(2047)).unwrap();
        validate_wim_lookup_table(&mut reader).unwrap();
        assert_eq!(reader.stream_position().unwrap(), 2047);
    }

    #[test]
    fn plans_wim_split_across_iso_extents() {
        let mut bytes = lookup_fixture();
        resource(&mut bytes, 96, 2, 12, 256, 12);
        let mut contiguous = fixture(&bytes, 2128);
        let mut file = extent_fixture(&bytes);
        file.rewind().unwrap();
        let mut before = Vec::new();
        file.read_to_end(&mut before).unwrap();
        let mut extents = lookup_extents();

        for (limit, sizes) in [(336, vec![336]), (335, vec![278, 274])] {
            let expected = plan_wim_split(&mut contiguous, limit).unwrap();
            assert_eq!(contiguous.stream_position().unwrap(), 17);
            assert_eq!(
                expected
                    .iter()
                    .map(|part| part.size_bytes)
                    .collect::<Vec<_>>(),
                sizes
            );
            {
                let mut reader = extents.reader(&mut file).unwrap();
                reader.seek(SeekFrom::Start(2047)).unwrap();
                assert_eq!(plan_wim_split(&mut reader, limit).unwrap(), expected);
                assert_eq!(reader.stream_position().unwrap(), 2047);
            }
            file.rewind().unwrap();
            let mut after = Vec::new();
            file.read_to_end(&mut after).unwrap();
            assert_eq!(after, before);
        }

        extents.extents.last_mut().unwrap().size_bytes -= 1;
        extents.size_bytes -= 1;
        {
            let mut reader = extents.reader(&mut file).unwrap();
            reader.seek(SeekFrom::Start(2047)).unwrap();
            assert_eq!(
                plan_wim_split(&mut reader, 336).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(reader.stream_position().unwrap(), 2047);
        }
        file.rewind().unwrap();
        let mut after = Vec::new();
        file.read_to_end(&mut after).unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn rejects_lookup_resource_outside_logical_extent_stream() {
        let mut bytes = lookup_fixture();
        resource(&mut bytes, 2078, 4, 8, 4096, 32);
        let mut file = extent_fixture(&bytes);
        let extents = lookup_extents();
        let mut reader = extents.reader(&mut file).unwrap();
        reader.seek(SeekFrom::Start(2128)).unwrap();
        assert_eq!(
            validate_wim_lookup_table(&mut reader).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(reader.stream_position().unwrap(), 2128);
    }

    #[test]
    fn rejects_truncated_lookup_across_iso_extents() {
        let mut file = extent_fixture(&lookup_fixture());
        let handle = file.try_clone().unwrap();
        let extents = lookup_extents();
        let mut reader = extents.reader(&mut file).unwrap();
        reader.seek(SeekFrom::Start(31)).unwrap();
        handle.set_len(8271).unwrap();
        assert_eq!(
            validate_wim_lookup_table(&mut reader).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(reader.stream_position().unwrap(), 31);
    }

    fn reject_lookup(bytes: &[u8], len: u64) {
        let mut file = fixture(bytes, len);
        assert_eq!(
            validate_wim_lookup_table(&mut file).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(file.stream_position().unwrap(), 17);
    }

    #[test]
    fn validates_empty_and_rejects_misaligned_or_truncated_lookup_tables() {
        let mut bytes = lookup_fixture();
        resource(&mut bytes, 48, 2, 0, 0, 0);
        let mut file = fixture(&bytes, 2128);
        validate_wim_lookup_table(&mut file).unwrap();
        assert_eq!(file.stream_position().unwrap(), 17);
        for size in [1, 49, 51, 99] {
            resource(&mut bytes, 48, 2, size, 2028, size);
            reject_lookup(&bytes, 2128);
        }
        reject_lookup(&lookup_fixture(), 2127);
    }

    #[test]
    fn rejects_invalid_lookup_resource_ranges() {
        for offset in [207, 2121, u64::MAX - 3] {
            let mut bytes = lookup_fixture();
            resource(&mut bytes, 2078, 4, 8, offset, 32);
            reject_lookup(&bytes, 2128);
        }
        let mut bytes = lookup_fixture();
        resource(&mut bytes, 48, 2, 100, u64::MAX - 49, 100);
        reject_lookup(&bytes, 2128);
    }

    #[test]
    fn rejects_unsupported_lookup_layouts() {
        for flags in [1, 4, 8, 16, 128] {
            let mut bytes = lookup_fixture();
            resource(&mut bytes, 48, flags, 100, 2028, 100);
            reject_lookup(&bytes, 2128);
        }
        let mut bytes = lookup_fixture();
        resource(&mut bytes, 48, 2, 100, 2028, 150);
        reject_lookup(&bytes, 2128);
        for flags in [1, 8, 16, 128] {
            let mut bytes = lookup_fixture();
            resource(&mut bytes, 2078, flags, 8, 256, 8);
            reject_lookup(&bytes, 2128);
        }
        let mut bytes = lookup_fixture();
        resource(&mut bytes, 2078, 0, 8, 256, 32);
        reject_lookup(&bytes, 2128);
        for part in [0u16, 2] {
            let mut bytes = lookup_fixture();
            bytes[2102..2104].copy_from_slice(&part.to_le_bytes());
            reject_lookup(&bytes, 2128);
        }
        let mut bytes = lookup_fixture();
        bytes[42..44].copy_from_slice(&2u16.to_le_bytes());
        reject_lookup(&bytes, 2128);
        let mut bytes = lookup_fixture();
        bytes[12..16].copy_from_slice(&0xe00u32.to_le_bytes());
        reject_lookup(&bytes, 2128);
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
        let mut file = virtual_file::VirtualFile::new(bytes.to_vec(), offset + 16);
        file.seek(SeekFrom::Start(17)).unwrap();
        let parsed = read_wim_header(&mut file).unwrap();
        assert_eq!(parsed.lookup_table.offset, offset);
        assert_eq!(parsed.boot_metadata.stored_size, 0);
        assert_eq!(parsed.integrity.stored_size, 0);
        assert_eq!(file.stream_position().unwrap(), 17);
    }
}
