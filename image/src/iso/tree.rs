use super::{
    DESCRIPTORS, DirectoryExtent, IsoEntry, IsoFileExtents, MAX_DIRECTORY_ENTRIES, SECTOR,
    directory_records, install_wim_extents, parse_volume,
};
use crate::invalid;
use crate::regular::windows_path;
use crate::transfer::with_position;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{self, Read, Seek, SeekFrom};

const MAX_DEPTH: usize = 12;
const MAX_PATH: usize = 1024;
const MAX_NAMES: usize = 16 << 20;
const MAX_TREE_BYTES: u64 = 64 << 20;
const MAX_DIRECTORIES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoTreeEntry {
    pub path: String,
    /// None for a directory. File sections remain in logical read order.
    pub file: Option<IsoFileExtents>,
}

/// Inventory a bounded primary ISO9660 tree, without following alternate
/// namespaces or host paths. Only INSTALL.WIM may have multiple extents.
/// Directories may omit both dot records. Otherwise `.` and `..` must be
/// the first two records and match the exact current and parent extents.
/// The root is its own parent. Invalid references return `InvalidData`.
/// Returns directories before children and restores the caller's cursor.
pub fn read_iso_tree<R: Read + Seek>(source: &mut R) -> io::Result<Vec<IsoTreeEntry>> {
    with_position(source, |source| {
        let first_data = namespace_end(source)?;
        let (volume, root) = parse_volume(source)?;
        let mut state = Inventory {
            ranges: BTreeMap::from([(0, first_data)]),
            pending: VecDeque::new(),
            names: HashSet::new(),
            entries: Vec::new(),
            name_bytes: 0,
            dir_bytes: 0,
            directories: 0,
        };
        state.claim(&root)?;
        let root_extent = DirectoryExtent::from(&root);
        state.enqueue(String::new(), root, root_extent, 0)?;
        let mut count = 0;
        while let Some(pending) = state.pending.pop_front() {
            let parent = pending.path;
            let current = DirectoryExtent::from(&pending.directory);
            let records = directory_records(
                source,
                &pending.directory,
                volume,
                super::RecordLayout::Sections,
                Some(pending.parent),
            )?;
            count += records.len();
            if count > MAX_DIRECTORY_ENTRIES {
                return Err(invalid("ISO tree record limit exceeded"));
            }
            let sources = parent == "SOURCES";
            if sources && let Some(install) = install_wim_extents(records.clone(), volume)? {
                for extent in &install.extents {
                    state.claim(extent)?;
                }
                state.insert("SOURCES/INSTALL.WIM".into(), Some(install))?;
            }
            for (entry, flags) in records {
                if sources && matches!(entry.name.as_str(), "INSTALL.WIM" | "INSTALL.WIM;1") {
                    continue;
                }
                if flags & 0x80 != 0 {
                    return Err(invalid("unsupported fragmented ISO tree entry"));
                }
                let name = leaf(&entry)?;
                if sources && is_install_sibling(&name.to_ascii_uppercase()) {
                    return Err(invalid("ambiguous ISO installation files"));
                }
                let path = if parent.is_empty() {
                    name
                } else {
                    format!("{parent}/{name}")
                };
                state.claim(&entry)?;
                if entry.is_dir {
                    state.insert(path.clone(), None)?;
                    state.enqueue(path, entry, current, pending.depth + 1)?;
                } else {
                    let file = IsoFileExtents {
                        size_bytes: entry.size_bytes,
                        extents: vec![entry],
                    };
                    state.insert(path, Some(file))?;
                }
            }
        }
        state.entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok(state.entries)
    })
}

fn namespace_end<R: Read + Seek>(source: &mut R) -> io::Result<u64> {
    source.seek(SeekFrom::Start(DESCRIPTORS))?;
    let mut primary = false;
    let mut descriptor = [0; SECTOR as usize];
    for i in 1..=super::MAX_DESCRIPTORS as u64 {
        source.read_exact(&mut descriptor)?;
        if &descriptor[1..7] != b"CD001\x01" {
            return Err(invalid("unsupported ISO namespace"));
        }
        match descriptor[0] {
            0 => {}
            1 if !primary && descriptor[157] == 0 && descriptor[181] == 2 => primary = true,
            255 if primary => return Ok(DESCRIPTORS + i * SECTOR),
            _ => {
                return Err(invalid(
                    "expected one primary ISO namespace without extensions",
                ));
            }
        }
    }
    Err(invalid("ISO descriptor limit exceeded"))
}

fn leaf(entry: &IsoEntry) -> io::Result<String> {
    let mut name = entry.name.as_str();
    if !entry.is_dir
        && let Some(versionless) = name.strip_suffix(";1")
    {
        name = versionless.strip_suffix('.').unwrap_or(versionless);
    }
    if name.is_empty() || matches!(name, "." | "..") || name.contains(';') || !windows_path(name) {
        return Err(invalid("invalid ISO tree component or version suffix"));
    }
    Ok(name.to_owned())
}

fn is_install_sibling(name: &str) -> bool {
    matches!(name, "INSTALL.ESD" | "INSTALL.WIM")
        || name
            .strip_prefix("INSTALL")
            .and_then(|s| s.strip_suffix(".SWM"))
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
}

struct PendingDirectory {
    path: String,
    directory: IsoEntry,
    parent: DirectoryExtent,
    depth: usize,
}

struct Inventory {
    ranges: BTreeMap<u64, u64>,
    pending: VecDeque<PendingDirectory>,
    names: HashSet<String>,
    entries: Vec<IsoTreeEntry>,
    name_bytes: usize,
    dir_bytes: u64,
    directories: usize,
}

impl Inventory {
    fn claim(&mut self, extent: &IsoEntry) -> io::Result<()> {
        if extent.size_bytes == 0 {
            return Ok(());
        }
        let start = extent.offset_bytes;
        let end = start
            .checked_add(extent.size_bytes)
            .ok_or_else(|| invalid("ISO extent overflows"))?;
        if self
            .ranges
            .range(..end)
            .next_back()
            .is_some_and(|(_, &old_end)| old_end > start)
        {
            return Err(invalid("overlapping or cyclic ISO tree extents"));
        }
        self.ranges.insert(start, end);
        Ok(())
    }

    fn enqueue(
        &mut self,
        path: String,
        directory: IsoEntry,
        parent: DirectoryExtent,
        depth: usize,
    ) -> io::Result<()> {
        self.directories += 1;
        self.dir_bytes += directory.size_bytes;
        if depth > MAX_DEPTH
            || self.directories > MAX_DIRECTORIES
            || self.dir_bytes > MAX_TREE_BYTES
        {
            return Err(invalid(
                "ISO tree depth, directory count or byte limit exceeded",
            ));
        }
        self.pending.push_back(PendingDirectory {
            path,
            directory,
            parent,
            depth,
        });
        Ok(())
    }

    fn insert(&mut self, path: String, file: Option<IsoFileExtents>) -> io::Result<()> {
        self.name_bytes += path.len();
        if path.len() > MAX_PATH || self.name_bytes > MAX_NAMES {
            return Err(invalid("ISO tree path limit exceeded"));
        }
        if !self.names.insert(path.to_ascii_uppercase()) {
            return Err(invalid("duplicate or case-colliding ISO path"));
        }
        self.entries.push(IsoTreeEntry { path, file });
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/support/iso.rs"]
mod fixture;

#[cfg(test)]
mod tests {
    use super::fixture::{add, iso};
    use super::read_iso_tree;
    use std::io::{Cursor, ErrorKind};

    fn nested(dots: &[(u8, u32, u32)]) -> Vec<u8> {
        let mut image = iso(b"install", false);
        image[21 * 2048..22 * 2048].fill(0);
        for &(id, block, size) in dots {
            add(&mut image, 21, &[id], block, size, 2);
        }
        add(&mut image, 21, b"BOOTX64.EFI;1", 22, 3, 0);
        image
    }

    fn assert_rejected(image: Vec<u8>) {
        let mut source = Cursor::new(image);
        source.set_position(73);
        let error = read_iso_tree(&mut source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(source.position(), 73);
    }

    #[test]
    fn only_tree_rejects_primary_root_extended_attributes() {
        use crate::iso::read_iso_root;

        let mut image = iso(b"install", false);
        // Move SOURCES out of block 19 before shifting the root past its attributes.
        image.copy_within(19 * 2048..20 * 2048, 25 * 2048);
        image[18 * 2048..20 * 2048].fill(0);
        add(&mut image, 18, b"SOURCES", 25, 2048, 2);
        add(&mut image, 18, b"EFI", 20, 2048, 2);
        let expected = read_iso_root(&mut Cursor::new(&image)).unwrap();

        image.copy_within(18 * 2048..19 * 2048, 19 * 2048);
        image[18 * 2048..19 * 2048].fill(0);
        image[16 * 2048 + 157] = 1;

        let mut source = Cursor::new(image);
        source.set_position(73);
        assert_eq!(read_iso_root(&mut source).unwrap(), expected);
        assert_eq!(source.position(), 73);
        let error = read_iso_tree(&mut source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(source.position(), 73);
    }

    #[test]
    fn valid_nested_and_root_dots_do_not_change_inventory() {
        let expected = read_iso_tree(&mut Cursor::new(iso(b"install", false))).unwrap();
        let mut image = nested(&[(0, 21, 2048), (1, 20, 2048)]);
        image[18 * 2048..19 * 2048].fill(0);
        add(&mut image, 18, &[0], 18, 2048, 2);
        add(&mut image, 18, &[1], 18, 2048, 2);
        add(&mut image, 18, b"SOURCES", 19, 2048, 2);
        add(&mut image, 18, b"EFI", 20, 2048, 2);
        assert_eq!(read_iso_tree(&mut Cursor::new(image)).unwrap(), expected);
    }

    #[test]
    fn redirected_self_into_payload_is_rejected_only_in_tree_mode() {
        let image = nested(&[(0, 22, 2048), (1, 20, 2048)]);
        let mut source = Cursor::new(image);
        assert!(crate::iso::find_uefi_x64(&mut source).unwrap().is_some());
        assert_rejected(source.into_inner());
    }

    #[test]
    fn wrong_parent_or_directory_size_restores_cursor() {
        assert_rejected(nested(&[(0, 21, 2048), (1, 18, 2048)]));
        assert_rejected(nested(&[(0, 21, 2048), (1, 20, 1024)]));
        assert_rejected(nested(&[(0, 21, 1024), (1, 20, 2048)]));
    }

    #[test]
    fn dot_records_must_be_a_single_leading_pair_when_present() {
        let current = (0, 21, 2048);
        let parent = (1, 20, 2048);
        assert_rejected(nested(&[current]));
        assert_rejected(nested(&[parent, current]));
        assert_rejected(nested(&[current, current, parent]));
        assert_rejected(nested(&[current, parent, parent]));
        let mut image = nested(&[]);
        add(&mut image, 21, &[0], 21, 2048, 2);
        add(&mut image, 21, &[1], 20, 2048, 2);
        assert_rejected(image);
    }
}
