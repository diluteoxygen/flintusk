use crate::invalid;
use crate::wim::{WimSplitPart, plan_wim_split};
use std::io::{self, Read, Seek, SeekFrom, Write};

pub(crate) mod tree;

const SECTOR: u64 = 2048;
const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const DESCRIPTORS: u64 = 16 * SECTOR;
const MAX_DESCRIPTORS: usize = 64;
const MAX_DIRECTORY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsoLayout {
    Plain,
    Hybrid,
    NotIso,
}

/// Detect an ISO image's layout from its volume descriptors and partition metadata.
///
/// A hybrid with a primary GPT signature requires a protective MBR entry.
/// A protective MBR requires matching primary and backup GPT structures,
/// checksums and non-overlapping partitions inside the usable range.
/// The first 64 volume descriptors must include the terminator.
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

    let primary = primary_descriptor(source, size)?;
    both32(&primary[80..88])?;
    source.seek(SeekFrom::Start(0))?;
    let mut mbr = [0; 512];
    source.read_exact(&mut mbr)?;
    if mbr[510..] != [0x55, 0xaa] {
        return Ok(IsoLayout::Plain);
    }
    let mut hybrid = false;
    let mut protective = false;
    for entry in mbr[446..510].chunks_exact(16) {
        if entry.iter().all(|&byte| byte == 0) {
            continue;
        }
        let start = u64::from(u32::from_le_bytes(entry[8..12].try_into().unwrap()));
        let count = u64::from(u32::from_le_bytes(entry[12..16].try_into().unwrap()));
        if !matches!(entry[0], 0 | 0x80) || entry[4] == 0 || count == 0 {
            return Err(invalid("invalid MBR partition entry"));
        }
        if !size.is_multiple_of(512) || start + count > size / 512 {
            return Err(invalid("MBR partition exceeds image size"));
        }
        if entry[4] == 0xee {
            if protective || start != 1 || count != (size / 512 - 1).min(u64::from(u32::MAX)) {
                return Err(invalid("invalid protective MBR partition"));
            }
            protective = true;
        }
        hybrid = true;
    }
    if protective {
        validate_gpt(source, size)?;
    } else if hybrid {
        let mut signature = [0; 8];
        source.read_exact(&mut signature)?;
        if &signature == GPT_SIGNATURE {
            return Err(invalid("GPT header without protective MBR partition"));
        }
    }
    Ok(if hybrid {
        IsoLayout::Hybrid
    } else {
        IsoLayout::Plain
    })
}

fn primary_descriptor<R: Read + Seek>(
    source: &mut R,
    size: u64,
) -> io::Result<[u8; SECTOR as usize]> {
    let mut offset = DESCRIPTORS;
    let mut primary = None;
    let mut descriptor = [0; SECTOR as usize];
    for _ in 0..MAX_DESCRIPTORS {
        if size.saturating_sub(offset) < SECTOR {
            return Err(invalid("truncated ISO volume descriptor"));
        }
        source.seek(SeekFrom::Start(offset))?;
        source.read_exact(&mut descriptor)?;
        if &descriptor[1..6] != b"CD001" || descriptor[6] != 1 {
            return Err(invalid("invalid ISO volume descriptor"));
        }
        match descriptor[0] {
            1 => {
                if primary.as_ref().is_some_and(|first| first != &descriptor) {
                    return Err(invalid("conflicting ISO primary volume descriptors"));
                }
                primary = Some(descriptor);
            }
            0 | 2 | 3 => (),
            255 => return primary.ok_or_else(|| invalid("invalid ISO volume descriptor type")),
            _ => return Err(invalid("invalid ISO volume descriptor type")),
        }
        offset += SECTOR;
    }
    Err(invalid("ISO descriptor limit exceeded"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoEntry {
    pub name: String,
    pub offset_bytes: u64,
    pub size_bytes: u64,
    pub is_dir: bool,
}

/// Check the primary volume and root records without traversing subdirectories.
/// Raw copying allows multi-extent files anywhere in the root directory.
pub fn validate_iso_volume<R: Read + Seek>(source: &mut R) -> io::Result<()> {
    crate::transfer::with_position(source, |source| {
        let (volume, root) = parse_volume(source)?;
        let records = directory_records(
            source,
            &root,
            volume,
            RecordLayout::RawCopy,
            Some(DirectoryExtent::from(&root)),
        )?;
        for (index, (entry, flags)) in records.iter().enumerate() {
            if flags & 0x80 != 0
                && (entry.is_dir
                    || entry.size_bytes == 0
                    || !entry.size_bytes.is_multiple_of(SECTOR)
                    || records.get(index + 1).is_none_or(|(next, next_flags)| {
                        next.name != entry.name
                            || next.size_bytes == 0
                            || next_flags & 0x7f != flags & 0x7f
                    }))
            {
                return Err(invalid("incomplete ISO file section chain"));
            }
        }
        Ok(())
    })
}

/// Read the primary ISO9660 root directory, preserving ISO identifiers (including
/// version suffixes) and excluding the current and parent directory records.
/// Supports single-volume images with 2048-byte logical blocks and contiguous,
/// single-extent entries. Names come from the primary descriptor (ISO9660).
/// Limits the root directory to 16 MiB and 100,000 non-dot entries.
/// Rejects literal dot names and identifiers containing path separators.
/// Restores the original stream position on success or error.
pub fn read_iso_root<R: Read + Seek>(source: &mut R) -> io::Result<Vec<IsoEntry>> {
    let position = source.stream_position()?;
    let result = parse_root(source);
    source.seek(SeekFrom::Start(position))?;
    result
}

/// Read one directory identified by an entry from the same primary ISO volume.
/// Uses the same record validation and limits as [read_iso_root].
/// Restores the original stream position on success or error.
pub fn read_iso_directory<R: Read + Seek>(
    source: &mut R,
    directory: &IsoEntry,
) -> io::Result<Vec<IsoEntry>> {
    let position = source.stream_position()?;
    let result = parse_volume(source)
        .and_then(|(volume_size, _)| parse_directory(source, directory, volume_size));
    source.seek(SeekFrom::Start(position))?;
    result
}

/// Find EFI/BOOT/BOOTX64.EFI (optionally suffixed with ;1) in the primary ISO volume.
/// Returns None if a path component is missing, or InvalidData for malformed
/// records, ambiguous path components, or unexpected entry types. Uses bounded
/// directory reads and restores the original stream position on success or error.
pub fn find_uefi_x64<R: Read + Seek>(source: &mut R) -> io::Result<Option<IsoEntry>> {
    find_iso_path(source, &["EFI", "BOOT"], "BOOTX64.EFI")
}

/// Find SOURCES/BOOT.WIM (optionally suffixed with ;1) in the primary ISO volume.
/// Returns None if a path component is missing, or InvalidData for malformed
/// records, ambiguous path components, or unexpected entry types. Uses bounded
/// directory reads and restores the original stream position on success or error.
pub fn find_windows_boot_wim<R: Read + Seek>(source: &mut R) -> io::Result<Option<IsoEntry>> {
    find_iso_path(source, &["SOURCES"], "BOOT.WIM")
}

// Called only after the install chain has been validated; the legacy
// single-extent path lookup rejects a fragmented sibling in this directory.
pub(crate) fn boot_with_install<R: Read + Seek>(source: &mut R) -> io::Result<IsoEntry> {
    let (volume, root) = parse_volume(source)?;
    let sources = unique_entry(parse_directory(source, &root, volume)?, "SOURCES", false)?
        .ok_or_else(|| invalid("missing SOURCES directory"))?;
    let mut boot = None;
    for (entry, flags) in parse_directory_records(source, &sources, volume, RecordLayout::Sections)?
    {
        let name = entry.name.strip_suffix(";1").unwrap_or(&entry.name);
        if name.eq_ignore_ascii_case("BOOT.WIM") {
            if name != "BOOT.WIM"
                || flags & 0x80 != 0
                || entry.is_dir
                || entry.size_bytes == 0
                || boot.is_some()
            {
                return Err(invalid("invalid or ambiguous ISO BOOT.WIM"));
            }
            boot = Some(entry);
        }
    }
    boot.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing ISO BOOT.WIM"))
}

/// Find SOURCES/INSTALL.WIM (optionally suffixed with ;1) in the primary ISO volume.
/// Matches identifiers case-sensitively and includes empty files. Returns None
/// for missing path components, or InvalidData for malformed or ambiguous records,
/// unsupported multi-extent files, or unexpected entry types. Restores the original
/// stream position on success or error.
pub fn find_windows_install_wim<R: Read + Seek>(source: &mut R) -> io::Result<Option<IsoEntry>> {
    find_iso_path(source, &["SOURCES"], "INSTALL.WIM")
}

/// File sections in directory-record order, with their exact combined byte length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoFileExtents {
    pub extents: Vec<IsoEntry>,
    pub size_bytes: u64,
}

impl IsoFileExtents {
    /// Open a logical stream over the file sections in directory-record order.
    /// Seeks are limited to the inclusive range from zero to the file length.
    /// Reads may stop at section boundaries and report premature EOF as an error.
    pub fn reader<'a, R: Read + Seek>(
        &'a self,
        source: &'a mut R,
    ) -> io::Result<impl Read + Seek + 'a> {
        let position = source.stream_position()?;
        let size = source.seek(SeekFrom::End(0))?;
        source.seek(SeekFrom::Start(position))?;
        let mut ends = Vec::with_capacity(self.extents.len());
        let mut length = 0u64;
        for entry in &self.extents {
            if entry.is_dir
                || entry
                    .offset_bytes
                    .checked_add(entry.size_bytes)
                    .is_none_or(|end| end > size)
            {
                return Err(invalid("invalid ISO file extent"));
            }
            length = length
                .checked_add(entry.size_bytes)
                .ok_or_else(|| invalid("ISO file length overflows"))?;
            ends.push(length);
        }
        if length != self.size_bytes || ends.is_empty() {
            return Err(invalid("inconsistent ISO file length"));
        }
        Ok(IsoExtentReader {
            source,
            file: self,
            ends,
            position: 0,
        })
    }
}

struct IsoExtentReader<'a, R> {
    source: &'a mut R,
    file: &'a IsoFileExtents,
    ends: Vec<u64>,
    position: u64,
}

impl<R: Read + Seek> Read for IsoExtentReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.position == self.file.size_bytes {
            return Ok(0);
        }
        let index = self.ends.partition_point(|&end| end <= self.position);
        let entry = &self.file.extents[index];
        let remaining = self.ends[index] - self.position;
        let offset = entry.offset_bytes + (entry.size_bytes - remaining);
        let len = remaining.min(buffer.len() as u64) as usize;
        self.source.seek(SeekFrom::Start(offset))?;
        let read = self.source.read(&mut buffer[..len])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ISO file extent",
            ));
        }
        self.position += read as u64;
        Ok(read)
    }
}

impl<R> Seek for IsoExtentReader<'_, R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.file.size_bytes.checked_add_signed(offset),
        }
        .filter(|&position| position <= self.file.size_bytes)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek outside ISO file"))?;
        self.position = position;
        Ok(position)
    }
}

/// Find SOURCES/INSTALL.WIM (optionally suffixed with ;1), including multi-extent
/// files. Requires consecutive sections with matching identifiers and flags,
/// block-aligned non-final lengths and non-overlapping, in-volume extents.
/// Returns None for a missing path and restores the source position on all results.
pub fn find_windows_install_wim_extents<R: Read + Seek>(
    source: &mut R,
) -> io::Result<Option<IsoFileExtents>> {
    let position = source.stream_position()?;
    let result = (|| {
        let (volume_size, root) = parse_volume(source)?;
        let Some(directory) = unique_entry(
            parse_directory(source, &root, volume_size)?,
            "SOURCES",
            false,
        )?
        else {
            return Ok(None);
        };
        let records =
            parse_directory_records(source, &directory, volume_size, RecordLayout::Sections)?;
        install_wim_extents(records, volume_size)
    })();
    source.seek(SeekFrom::Start(position))?;
    result
}

/// Plan split WIM parts for SOURCES/INSTALL.WIM in the primary ISO volume.
/// Supports contiguous and multi-extent files. Source resource offsets in the
/// plan are relative to the logical WIM stream, not the ISO image.
/// Returns None if the path is missing. Restores the original ISO stream
/// position on success or error, including when planning fails.
pub fn plan_windows_install_wim_split<R: Read + Seek>(
    source: &mut R,
    part_size_limit: u64,
) -> io::Result<Option<Vec<WimSplitPart>>> {
    let position = source.stream_position()?;
    let result = (|| {
        let Some(extents) = find_windows_install_wim_extents(source)? else {
            return Ok(None);
        };
        let mut stream = extents.reader(source)?;
        plan_wim_split(&mut stream, part_size_limit).map(Some)
    })();
    source.seek(SeekFrom::Start(position))?;
    result
}

fn install_wim_extents(
    records: Vec<(IsoEntry, u8)>,
    volume_size: u64,
) -> io::Result<Option<IsoFileExtents>> {
    let mut extents: Vec<IsoEntry> = Vec::new();
    let mut size_bytes = 0u64;
    let mut pending_flags = None;
    let mut shadow = false;
    for (entry, flags) in records {
        let continued = flags & 0x80 != 0;
        let matches = matches!(entry.name.as_str(), "INSTALL.WIM" | "INSTALL.WIM;1");
        if let Some(expected_flags) = pending_flags {
            if entry.name != extents[0].name
                || flags & 0x7f != expected_flags
                || entry.size_bytes == 0
            {
                return Err(invalid("mismatched ISO file section"));
            }
        } else if !matches {
            if continued {
                return Err(invalid("unsupported ISO directory record"));
            }
            let name = entry.name.strip_suffix(";1").unwrap_or(&entry.name);
            shadow |= name.eq_ignore_ascii_case("INSTALL.WIM");
            continue;
        } else if !extents.is_empty() {
            return Err(invalid("ambiguous ISO path component"));
        }
        if entry.is_dir
            || (continued && (entry.size_bytes == 0 || !entry.size_bytes.is_multiple_of(SECTOR)))
        {
            return Err(invalid("invalid ISO file section"));
        }
        size_bytes = size_bytes
            .checked_add(entry.size_bytes)
            .filter(|&size| size <= volume_size)
            .ok_or_else(|| invalid("ISO file length exceeds volume"))?;
        extents.push(entry);
        pending_flags = continued.then_some(flags & 0x7f);
    }
    if pending_flags.is_some() {
        return Err(invalid("incomplete ISO file section chain"));
    }
    if extents.is_empty() {
        return Ok(None);
    }
    if shadow {
        return Err(invalid("ambiguous ISO installation path"));
    }
    let mut by_offset: Vec<_> = extents.iter().collect();
    by_offset.sort_unstable_by_key(|entry| entry.offset_bytes);
    if by_offset
        .windows(2)
        .any(|pair| pair[0].offset_bytes + pair[0].size_bytes > pair[1].offset_bytes)
    {
        return Err(invalid("overlapping ISO file sections"));
    }
    Ok(Some(IsoFileExtents {
        extents,
        size_bytes,
    }))
}

fn find_iso_path<R: Read + Seek>(
    source: &mut R,
    directories: &[&str],
    filename: &str,
) -> io::Result<Option<IsoEntry>> {
    let position = source.stream_position()?;
    let result = (|| {
        let (volume_size, mut directory) = parse_volume(source)?;
        for &name in directories {
            let entries = parse_directory(source, &directory, volume_size)?;
            let Some(entry) = unique_entry(entries, name, false)? else {
                return Ok(None);
            };
            directory = entry;
        }
        let entries = parse_directory(source, &directory, volume_size)?;
        let entry = unique_entry(entries, filename, true)?;
        if entry.as_ref().is_some_and(|entry| entry.is_dir) {
            return Err(invalid("expected an ISO file"));
        }
        Ok(entry)
    })();
    source.seek(SeekFrom::Start(position))?;
    result
}

fn unique_entry(
    entries: Vec<IsoEntry>,
    wanted: &str,
    versioned: bool,
) -> io::Result<Option<IsoEntry>> {
    let mut selected = None;
    let mut shadow = false;
    for entry in entries {
        let mut name = entry.name.as_str();
        if versioned {
            name = name.strip_suffix(";1").unwrap_or(name);
        }
        if name == wanted {
            if selected.replace(entry).is_some() {
                return Err(invalid("ambiguous ISO path component"));
            }
        } else if name.eq_ignore_ascii_case(wanted) {
            shadow = true;
        }
    }
    if shadow && selected.is_some() {
        return Err(invalid("ambiguous ISO path component"));
    }
    Ok(selected)
}

/// Read up to `buffer.len()` bytes from a file entry in the same primary ISO volume.
/// The offset is relative to the file. Returns zero at or beyond EOF.
/// Rejects directories and invalid extents, even for an empty read.
/// Restores the original stream position on success or error.
pub fn read_iso_file<R: Read + Seek>(
    source: &mut R,
    entry: &IsoEntry,
    offset: u64,
    buffer: &mut [u8],
) -> io::Result<usize> {
    let position = source.stream_position()?;
    let result = (|| {
        validate_file_extent(source, entry)?;
        let len = entry
            .size_bytes
            .saturating_sub(offset)
            .min(buffer.len() as u64) as usize;
        if len != 0 {
            source.seek(SeekFrom::Start(entry.offset_bytes + offset))?;
            source.read_exact(&mut buffer[..len])?;
        }
        Ok(len)
    })();
    source.seek(SeekFrom::Start(position))?;
    result
}

/// Copy a contiguous file entry from the same primary ISO volume to a writer.
/// Returns the number of bytes copied, using a fixed-size buffer.
/// Rejects directories and invalid extents before writing. Restores the original
/// source position on success or error. The destination may be partially written
/// on an I/O error.
pub fn copy_iso_file<R: Read + Seek, W: Write>(
    source: &mut R,
    entry: &IsoEntry,
    destination: &mut W,
) -> io::Result<u64> {
    let position = source.stream_position()?;
    let result = (|| {
        validate_file_extent(source, entry)?;
        source.seek(SeekFrom::Start(entry.offset_bytes))?;
        let mut remaining = entry.size_bytes;
        let mut buffer = [0; 64 * 1024];
        while remaining != 0 {
            let len = remaining.min(buffer.len() as u64) as usize;
            source.read_exact(&mut buffer[..len])?;
            destination.write_all(&buffer[..len])?;
            remaining -= len as u64;
        }
        Ok(entry.size_bytes)
    })();
    source.seek(SeekFrom::Start(position))?;
    result
}

fn validate_file_extent<R: Read + Seek>(source: &mut R, entry: &IsoEntry) -> io::Result<()> {
    let (volume_size, _) = parse_volume(source)?;
    if entry.is_dir {
        return Err(invalid("expected an ISO file"));
    }
    if !entry.offset_bytes.is_multiple_of(SECTOR)
        || entry
            .offset_bytes
            .checked_add(entry.size_bytes)
            .is_none_or(|end| end > volume_size)
    {
        return Err(invalid("invalid ISO file extent"));
    }
    Ok(())
}

fn both32(field: &[u8]) -> io::Result<u32> {
    let little = u32::from_le_bytes(field[..4].try_into().unwrap());
    let big = u32::from_be_bytes(field[4..8].try_into().unwrap());
    if little != big {
        return Err(invalid("inconsistent ISO numeric field"));
    }
    Ok(little)
}

fn both16(field: &[u8]) -> io::Result<u16> {
    let little = u16::from_le_bytes(field[..2].try_into().unwrap());
    let big = u16::from_be_bytes(field[2..4].try_into().unwrap());
    if little != big {
        return Err(invalid("inconsistent ISO numeric field"));
    }
    Ok(little)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordLayout {
    Contiguous,
    Sections,
    RawCopy,
}

fn parse_record(record: &[u8], volume_size: u64, layout: RecordLayout) -> io::Result<IsoEntry> {
    if record.len() < 34 || !record.len().is_multiple_of(2) {
        return Err(invalid("invalid ISO directory record length"));
    }
    let name_len = usize::from(record[32]);
    let name_end = 33 + name_len;
    if name_len == 0 || name_end + usize::from(name_len.is_multiple_of(2)) > record.len() {
        return Err(invalid("invalid ISO identifier length"));
    }
    if (layout == RecordLayout::Contiguous && record[25] & 0x80 != 0)
        || both16(&record[28..32])? != 1
    {
        return Err(invalid("unsupported ISO directory record"));
    }
    let offset_bytes = (u64::from(both32(&record[2..10])?) + u64::from(record[1])) * SECTOR;
    let size_bytes = u64::from(both32(&record[10..18])?);
    // Only the raw-copy probe can discard the physical gaps after checking bounds.
    let gaps = match (record[26], record[27]) {
        (0, 0) => 0,
        (unit, gap)
            if layout == RecordLayout::RawCopy
                && unit != 0
                && gap != 0
                && record[25] & 2 == 0
                && record[1] == 0 =>
        {
            size_bytes.saturating_sub(1) / (u64::from(unit) * SECTOR) * u64::from(gap) * SECTOR
        }
        _ => return Err(invalid("unsupported ISO directory record")),
    };
    if offset_bytes + size_bytes + gaps > volume_size {
        return Err(invalid("ISO extent exceeds volume"));
    }
    let identifier = &record[33..name_end];
    let name = match identifier {
        [0] => ".".into(),
        [1] => "..".into(),
        _ => {
            if !identifier.iter().all(|byte| matches!(byte, 0x20..=0x7e)) {
                return Err(invalid("invalid ISO identifier"));
            }
            if matches!(identifier, b"." | b"..")
                || identifier.contains(&b'/')
                || identifier.contains(&b'\\')
            {
                return Err(invalid("unsafe ISO identifier"));
            }
            String::from_utf8(identifier.to_vec()).unwrap()
        }
    };
    Ok(IsoEntry {
        name,
        offset_bytes,
        size_bytes,
        is_dir: record[25] & 2 != 0,
    })
}

fn parse_root<R: Read + Seek>(source: &mut R) -> io::Result<Vec<IsoEntry>> {
    let (volume_size, root) = parse_volume(source)?;
    parse_directory(source, &root, volume_size)
}

fn parse_volume<R: Read + Seek>(source: &mut R) -> io::Result<(u64, IsoEntry)> {
    let size = source.seek(SeekFrom::End(0))?;
    let primary = primary_descriptor(source, size)?;
    if u64::from(both16(&primary[128..132])?) != SECTOR
        || both16(&primary[120..124])? != 1
        || both16(&primary[124..128])? != 1
    {
        return Err(invalid("unsupported ISO volume geometry"));
    }
    let volume_size = u64::from(both32(&primary[80..88])?) * SECTOR;
    if volume_size > size {
        return Err(invalid("ISO volume exceeds image size"));
    }
    let root = &primary[156..190];
    if root[0] != 34 || root[32] != 1 || root[33] != 0 {
        return Err(invalid("invalid ISO root record"));
    }
    let root = parse_record(root, volume_size, RecordLayout::Contiguous)?;
    if !root.is_dir || root.size_bytes == 0 {
        return Err(invalid("invalid ISO root directory"));
    }
    Ok((volume_size, root))
}

fn parse_directory<R: Read + Seek>(
    source: &mut R,
    directory: &IsoEntry,
    volume_size: u64,
) -> io::Result<Vec<IsoEntry>> {
    Ok(
        parse_directory_records(source, directory, volume_size, RecordLayout::Contiguous)?
            .into_iter()
            .map(|(entry, _)| entry)
            .collect(),
    )
}

fn parse_directory_records<R: Read + Seek>(
    source: &mut R,
    directory: &IsoEntry,
    volume_size: u64,
    layout: RecordLayout,
) -> io::Result<Vec<(IsoEntry, u8)>> {
    directory_records(source, directory, volume_size, layout, None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DirectoryExtent {
    offset: u64,
    size: u64,
}

impl From<&IsoEntry> for DirectoryExtent {
    fn from(entry: &IsoEntry) -> Self {
        Self {
            offset: entry.offset_bytes,
            size: entry.size_bytes,
        }
    }
}

/// Supplying the parent validates directory references. Legacy path
/// lookups skip dot records without interpreting their directory references.
fn directory_records<R: Read + Seek>(
    source: &mut R,
    directory: &IsoEntry,
    volume_size: u64,
    layout: RecordLayout,
    tree_parent: Option<DirectoryExtent>,
) -> io::Result<Vec<(IsoEntry, u8)>> {
    if !directory.is_dir || directory.size_bytes == 0 {
        return Err(invalid("invalid ISO directory"));
    }
    if !directory.offset_bytes.is_multiple_of(SECTOR)
        || directory
            .offset_bytes
            .checked_add(directory.size_bytes)
            .is_none_or(|end| end > volume_size)
    {
        return Err(invalid("invalid ISO directory extent"));
    }
    if directory.size_bytes > MAX_DIRECTORY_BYTES {
        return Err(invalid("ISO directory exceeds byte limit"));
    }
    source.seek(SeekFrom::Start(directory.offset_bytes))?;
    let mut entries = Vec::new();
    let mut remaining = directory.size_bytes;
    let mut block = [0; SECTOR as usize];
    while remaining != 0 {
        let len = remaining.min(SECTOR) as usize;
        source.read_exact(&mut block[..len])?;
        let mut records = &block[..len];
        let mut expect_parent = false;
        while let Some(&length) = records.first() {
            if length == 0 {
                if records.iter().any(|&byte| byte != 0) {
                    return Err(invalid("invalid ISO directory padding"));
                }
                break;
            }
            let record = records
                .get(..usize::from(length))
                .ok_or_else(|| invalid("truncated ISO directory record"))?;
            let entry = parse_record(record, volume_size, layout)?;
            if tree_parent.is_some() && layout != RecordLayout::RawCopy {
                let end = 33 + usize::from(record[32]);
                if record[1] != 0
                    || !matches!(record[25], 0 | 2 | 0x80)
                    || record.len() != end.next_multiple_of(2)
                    || record[end..].iter().any(|&b| b != 0)
                    || (matches!(entry.name.as_str(), "." | "..") && !entry.is_dir)
                {
                    return Err(invalid(
                        "unsupported ISO flags, attributes or system-use area",
                    ));
                }
            }
            if let Some(parent) = tree_parent {
                if matches!(entry.name.as_str(), "." | "..") && !entry.is_dir {
                    return Err(invalid("invalid ISO root reference"));
                }
                if expect_parent {
                    if entry.name != ".." || DirectoryExtent::from(&entry) != parent {
                        return Err(invalid("invalid ISO parent directory reference"));
                    }
                    expect_parent = false;
                } else if entry.name == "." {
                    if remaining != directory.size_bytes
                        || records.len() != len
                        || DirectoryExtent::from(&entry) != DirectoryExtent::from(directory)
                    {
                        return Err(invalid("invalid ISO current directory reference"));
                    }
                    expect_parent = true;
                } else if entry.name == ".." {
                    return Err(invalid("misplaced ISO parent directory reference"));
                }
            }
            if !matches!(&record[33..33 + usize::from(record[32])], [0] | [1]) {
                if entries.len() == MAX_DIRECTORY_ENTRIES {
                    return Err(invalid("ISO directory exceeds entry limit"));
                }
                entries.push((entry, record[25]));
            } else if record[25] & 0x80 != 0
                || entries.last().is_some_and(|(_, flags)| flags & 0x80 != 0)
            {
                return Err(invalid("unsupported ISO directory record"));
            }
            records = &records[record.len()..];
        }
        if expect_parent {
            return Err(invalid("missing ISO parent directory reference"));
        }
        remaining -= len as u64;
    }
    Ok(entries)
}

fn validate_gpt<R: Read + Seek>(source: &mut R, size: u64) -> io::Result<()> {
    let sectors = size / 512;
    source.seek(SeekFrom::Start(512))?;
    let mut header = [0; 512];
    source.read_exact(&mut header)?;
    let field32 = |offset| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
    let field64 = |offset| u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap());
    let header_size = field32(12) as usize;
    if &header[..8] != GPT_SIGNATURE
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
        || table_bytes > 16 << 20
        || header[56..72] == [0; 16]
        || table < 2
        || table
            .checked_add(table_sectors)
            .is_none_or(|end| end > first)
        || first > last
        || last >= backup
        || backup != sectors - 1
        || backup - last <= table_sectors
    {
        return Err(invalid("invalid GPT partition array bounds"));
    }

    let backup_table = backup - table_sectors;
    header[24..32].copy_from_slice(&backup.to_le_bytes());
    header[32..40].copy_from_slice(&1u64.to_le_bytes());
    header[72..80].copy_from_slice(&backup_table.to_le_bytes());
    let crc = crc32fast::hash(&header[..header_size]);
    header[16..20].copy_from_slice(&crc.to_le_bytes());
    source.seek(SeekFrom::Start(backup * 512))?;
    let mut mirror = [0; 512];
    source.read_exact(&mut mirror)?;
    if header[..header_size] != mirror[..header_size] {
        return Err(invalid("inconsistent GPT backup header"));
    }

    source.seek(SeekFrom::Start(table * 512))?;
    let mut entries = vec![0; table_bytes as usize];
    source.read_exact(&mut entries)?;
    if crc32fast::hash(&entries) != table_crc {
        return Err(invalid("invalid GPT partition array checksum"));
    }
    source.seek(SeekFrom::Start(backup_table * 512))?;
    let mut buffer = [0; 8192];
    for chunk in entries.chunks(buffer.len()) {
        source.read_exact(&mut buffer[..chunk.len()])?;
        if &buffer[..chunk.len()] != chunk {
            return Err(invalid("inconsistent GPT backup array"));
        }
    }
    let mut ids = std::collections::HashSet::new();
    let mut ranges = Vec::new();
    for entry in entries.chunks_exact(entry_size as usize) {
        if entry[..16] == [0; 16] {
            continue;
        }
        let start = u64::from_le_bytes(entry[32..40].try_into().unwrap());
        let end = u64::from_le_bytes(entry[40..48].try_into().unwrap());
        let id = &entry[16..32];
        if start < first || end > last || start > end || id == [0; 16] || !ids.insert(id) {
            return Err(invalid("invalid GPT partition bounds or identity"));
        }
        ranges.push((start, end));
    }
    ranges.sort_unstable();
    if ranges.is_empty() || ranges.windows(2).any(|pair| pair[0].1 >= pair[1].0) {
        return Err(invalid("empty or overlapping GPT partitions"));
    }
    Ok(())
}

#[cfg(test)]
mod descriptor_tests {
    use super::{DESCRIPTORS, IsoLayout, MAX_DESCRIPTORS, SECTOR, detect_iso};
    use std::io::{Cursor, ErrorKind};

    #[test]
    fn terminator_must_fit_within_the_descriptor_limit() {
        let start = DESCRIPTORS as usize;
        let sector = SECTOR as usize;
        let mut image = vec![0; start + (MAX_DESCRIPTORS + 1) * sector];
        for descriptor in image[start..].chunks_exact_mut(sector) {
            descriptor[..7].copy_from_slice(b"\x00CD001\x01");
        }
        image[start] = 1;
        image[start + MAX_DESCRIPTORS * sector] = 255;
        let mut source = Cursor::new(image);
        source.set_position(17);
        assert_eq!(
            detect_iso(&mut source).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(source.position(), 17);

        source.get_mut()[start + (MAX_DESCRIPTORS - 1) * sector] = 255;
        assert_eq!(detect_iso(&mut source).unwrap(), IsoLayout::Plain);
        assert_eq!(source.position(), 17);
    }
}
