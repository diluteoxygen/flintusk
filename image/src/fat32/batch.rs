use super::names::{Fat32Names, Names};
use super::{
    Fat32DataWriter, SECTOR_SIZE, allocation_metadata, checked_partition, fsinfo_sector,
    read_directory_chain, short_entry, validate_tree, write_all_at,
};
use crate::transfer::MediaObserver;
use crate::{MediaEntry, invalid};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::ops::Range;

const DIRECTORY_BUDGET: usize = 64 * 1024 * 1024;
const EOC: u32 = 0x0fff_ffff;

pub(crate) fn validate_names(entries: &[MediaEntry], mode: Fat32Names) -> io::Result<()> {
    fresh_names(entries, mode).map(drop)
}

fn fresh_names(entries: &[MediaEntry], mode: Fat32Names) -> io::Result<HashMap<&str, Names>> {
    let mut directories = HashMap::from([("", Names::read(&[], mode, false)?)]);
    for entry in entries {
        let path = entry.path.as_str();
        let (parent, leaf) = path.rsplit_once('/').unwrap_or(("", path));
        let names = directories
            .get_mut(parent)
            .ok_or_else(|| invalid("missing planned parent"))?;
        names.prepare(leaf, if entry.is_dir { 0x10 } else { 0x20 }, 0, 0)?;
        if entry.is_dir {
            directories.insert(path, Names::read(&[], mode, path == "SOURCES")?);
        }
    }
    Ok(directories)
}

pub(crate) fn check_fresh_capacity(
    entries: &[MediaEntry],
    mode: Fat32Names,
    capacity: u64,
) -> io::Result<()> {
    let layout = super::fat32_layout(capacity)?;
    let cluster = u64::from(layout.sectors_per_cluster) * SECTOR_SIZE;
    let directories = fresh_names(entries, mode)?;
    let mut files = 0u64;
    for entry in entries {
        if !entry.is_dir {
            files = files
                .checked_add(entry.size_bytes.div_ceil(cluster))
                .ok_or_else(|| invalid("FAT32 capacity calculation overflows"))?;
        }
    }
    let mut dir_clusters = 0u64;
    for (path, names) in directories {
        let slots = names.end() + if path.is_empty() { 0 } else { 2 };
        let count = (slots as u64 * 32).div_ceil(cluster).max(1);
        if slots > 65_536 || (mode == Fat32Names::Strict && count > 1) {
            return Err(io::Error::new(
                ErrorKind::StorageFull,
                "FAT32 directory is full",
            ));
        }
        dir_clusters += count;
    }
    if dir_clusters * cluster > DIRECTORY_BUDGET as u64
        || files
            .checked_add(dir_clusters)
            .is_none_or(|n| n > u64::from(layout.cluster_count))
    {
        return Err(io::Error::new(
            ErrorKind::StorageFull,
            "media does not fit the FAT32 volume",
        ));
    }
    Ok(())
}

#[derive(Debug)]
pub enum Fat32CommitError {
    Recovered(io::Error),
    Uncertain {
        cause: io::Error,
        recovery: io::Error,
    },
}

impl std::fmt::Display for Fat32CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Recovered(error) => write!(f, "{error}; FAT32 metadata restored, retry possible"),
            Self::Uncertain { cause, recovery } => {
                write!(
                    f,
                    "{cause}; FAT32 recovery failed: {recovery}; discard this image"
                )
            }
        }
    }
}

impl std::error::Error for Fat32CommitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(match self {
            Self::Recovered(cause) | Self::Uncertain { cause, .. } => cause,
        })
    }
}

struct Directory {
    clusters: Vec<u32>,
    before: Vec<u8>,
    bytes: Vec<u8>,
    names: Names,
}

pub(crate) struct Batch<'a> {
    file: &'a File,
    offset: u64,
    root: u64,
    cluster_bytes: u64,
    fats: [u64; 2],
    first_free: u32,
    next: u32,
    end: u32,
    chains: Vec<Range<u32>>,
    names: Fat32Names,
    remaining_directory_bytes: usize,
    links: BTreeMap<u32, u32>,
    dirs: Vec<Directory>,
    regions: Vec<Option<(u64, u64)>>,
}

impl<'a> Batch<'a> {
    /// Long mode budgets the entire resulting directory tree; strict mode
    /// retains its staging limit for touched directories only.
    pub(crate) fn prepare(
        file: &'a File,
        offset: u64,
        capacity: u64,
        entries: &[MediaEntry],
        names: Fat32Names,
    ) -> io::Result<Self> {
        Self::prepare_with_limit(file, offset, capacity, entries, names, DIRECTORY_BUDGET)
    }

    fn prepare_with_limit(
        file: &'a File,
        offset: u64,
        capacity: u64,
        entries: &[MediaEntry],
        names: Fat32Names,
        directory_limit: usize,
    ) -> io::Result<Self> {
        let (layout, hidden) = checked_partition(file, offset, capacity)?;
        let free = allocation_metadata(file, offset, layout, hidden)?;
        let end = layout.cluster_count + 2;
        let first_free = end - free;
        let growth_limit = (names == Fat32Names::Long).then_some(directory_limit);
        let (_, live_bytes) = validate_tree(file, offset, layout, first_free, 2, growth_limit)?;
        let fat = offset + u64::from(layout.reserved_sectors) * SECTOR_SIZE;
        let mut batch = Self {
            file,
            offset,
            root: offset + u64::from(layout.first_data_sector) * SECTOR_SIZE,
            cluster_bytes: u64::from(layout.sectors_per_cluster) * SECTOR_SIZE,
            fats: [fat, fat + u64::from(layout.sectors_per_fat) * SECTOR_SIZE],
            first_free,
            next: first_free,
            end,
            chains: Vec::new(),
            names,
            remaining_directory_bytes: directory_limit - live_bytes,
            links: BTreeMap::new(),
            dirs: Vec::new(),
            regions: Vec::with_capacity(entries.len()),
        };
        let root = batch.existing(2, false)?;
        batch.dirs.push(root);
        let mut directories = HashMap::from([("", 0)]);
        for entry in entries {
            let path = entry.path.as_str();
            let (parent, leaf) = path.rsplit_once('/').unwrap_or(("", path));
            let parent = *directories
                .get(parent)
                .ok_or_else(|| invalid("missing FAT32 parent"))?;
            let region = if entry.is_dir {
                let id = batch.directory(parent, leaf, path == "SOURCES")?;
                if directories.insert(path, id).is_some() {
                    return Err(invalid("duplicate planned directory"));
                }
                None
            } else {
                let size = u32::try_from(entry.size_bytes)
                    .map_err(|_| invalid("file exceeds FAT32 size limit"))?;
                let first = batch.reserve(entry.size_bytes.div_ceil(batch.cluster_bytes))?;
                batch.insert(parent, leaf, 0x20, first, size)?;
                Some((batch.position(first.max(2)), entry.size_bytes))
            };
            batch.regions.push(region);
        }
        // Allocate directory extensions in single runs after the file runs.
        for index in 0..batch.dirs.len() {
            let dir = &batch.dirs[index];
            let count = dir.bytes.len() / batch.cluster_bytes as usize - dir.clusters.len();
            if count != 0 {
                let tail = *dir.clusters.last().unwrap();
                let first = batch.reserve(count as u64)?;
                batch.links.insert(tail, first);
                batch.dirs[index]
                    .clusters
                    .extend(first..first + count as u32);
            }
        }
        Ok(batch)
    }

    fn position(&self, cluster: u32) -> u64 {
        self.root + u64::from(cluster - 2) * self.cluster_bytes
    }

    fn reserve(&mut self, clusters: u64) -> io::Result<u32> {
        if clusters == 0 {
            return Ok(0);
        }
        if clusters > u64::from(self.end - self.next) {
            return Err(io::Error::new(
                ErrorKind::StorageFull,
                "insufficient FAT32 clusters",
            ));
        }
        let first = self.next;
        self.next += clusters as u32;
        self.chains.push(first..self.next);
        Ok(first)
    }

    fn existing(&mut self, first: u32, sources: bool) -> io::Result<Directory> {
        let (clusters, bytes) = read_directory_chain(
            self.file,
            self.root,
            self.fats[0],
            self.cluster_bytes,
            first,
            self.first_free,
        )?;
        if self.names == Fat32Names::Strict {
            self.budget(bytes.len())?;
        }
        let names = Names::read(&bytes, self.names, sources)?;
        Ok(Directory {
            clusters,
            before: bytes.clone(),
            bytes,
            names,
        })
    }

    fn budget(&mut self, bytes: usize) -> io::Result<()> {
        self.remaining_directory_bytes = self
            .remaining_directory_bytes
            .checked_sub(bytes)
            .ok_or_else(|| invalid("FAT32 directory staging budget exceeded"))?;
        Ok(())
    }

    fn insert(
        &mut self,
        parent: usize,
        name: &str,
        attrs: u8,
        first: u32,
        size: u32,
    ) -> io::Result<()> {
        let dir = &mut self.dirs[parent];
        let (slot, entries) = dir.names.prepare(name, attrs, first, size)?;
        let used = dir.names.end() * 32;
        if used > dir.bytes.len() {
            if self.names == Fat32Names::Strict || used > 65_536 * 32 {
                return Err(io::Error::new(
                    ErrorKind::StorageFull,
                    "FAT32 directory is full",
                ));
            }
            let target = used.next_multiple_of(self.cluster_bytes as usize);
            let growth = target - dir.bytes.len();
            self.budget(growth)?;
            self.dirs[parent].bytes.resize(target, 0);
        }
        let data = &mut self.dirs[parent].bytes;
        for (dst, entry) in data[slot * 32..].chunks_exact_mut(32).zip(entries) {
            dst.copy_from_slice(&entry);
        }
        if used < data.len() {
            data[used] = 0;
        }
        Ok(())
    }

    fn directory(&mut self, parent: usize, name: &str, sources: bool) -> io::Result<usize> {
        let dir = &self.dirs[parent];
        let existing = dir.names.directory(&dir.bytes, name)?;
        let directory = if let Some(first) = existing {
            self.existing(first, sources)?
        } else {
            let first = self.reserve(1)?;
            self.budget(self.cluster_bytes as usize)?;
            let ancestor = if parent == 0 {
                0
            } else {
                self.dirs[parent].clusters[0]
            };
            let mut bytes = vec![0; self.cluster_bytes as usize];
            bytes[..32].copy_from_slice(&short_entry(b".          ", 0x10, first, 0));
            bytes[32..64].copy_from_slice(&short_entry(b"..         ", 0x10, ancestor, 0));
            self.insert(parent, name, 0x10, first, 0)?;
            let names = Names::read(&bytes, self.names, sources)?;
            Directory {
                clusters: vec![first],
                before: Vec::new(),
                bytes,
                names,
            }
        };
        let index = self.dirs.len();
        self.dirs.push(directory);
        Ok(index)
    }

    pub(crate) fn writer(&self, index: usize) -> io::Result<Fat32DataWriter<'a>> {
        let (position, size) = self
            .regions
            .get(index)
            .copied()
            .flatten()
            .ok_or_else(|| invalid("missing FAT32 data region"))?;
        Fat32DataWriter::new(self.file, position, size)
    }

    pub(crate) fn finish(&self, mut writer: Fat32DataWriter<'_>) -> io::Result<()> {
        if writer.position != writer.end {
            return Err(invalid("short FAT32 payload"));
        }
        let used = (writer.end - self.root) % self.cluster_bytes;
        if used != 0 {
            let padding = (self.cluster_bytes - used) as usize;
            write_all_at(self.file, &[0; 32 * 1024][..padding], &mut writer.position)?;
        }
        Ok(())
    }

    fn info(&self, next: u32) -> [u8; 512] {
        fsinfo_sector(
            self.end - next,
            if next == self.end { u32::MAX } else { next },
        )
    }

    fn changes(&self) -> impl Iterator<Item = (u64, &[u8], Option<&[u8]>)> {
        let size = self.cluster_bytes as usize;
        self.dirs.iter().rev().flat_map(move |dir| {
            dir.clusters
                .iter()
                .zip(dir.bytes.chunks_exact(size))
                .enumerate()
                .filter_map(move |(index, (&cluster, bytes))| {
                    let before = dir.before.get(index * size..(index + 1) * size);
                    (before != Some(bytes)).then_some((self.position(cluster), bytes, before))
                })
        })
    }

    pub(crate) fn publish(&self, observer: &dyn MediaObserver) -> io::Result<()> {
        let mut file = self.file;
        self.publish_with(&mut file, observer)
    }

    fn publish_with(
        &self,
        io: &mut impl MetadataIo,
        observer: &dyn MediaObserver,
    ) -> io::Result<()> {
        // Until this barrier even new directories occupy only verified free bytes.
        for (at, bytes, before) in self.changes() {
            if before.is_none() {
                observer.check()?;
                io.put(at, bytes)?;
            }
        }
        io.sync()?;
        observer.check()?;
        if let Err(cause) = self.commit(io, observer) {
            return Err(match self.restore(io) {
                Ok(()) => io::Error::new(cause.kind(), Fat32CommitError::Recovered(cause)),
                Err(recovery) => io::Error::other(Fat32CommitError::Uncertain { cause, recovery }),
            });
        }
        Ok(())
    }

    fn commit(&self, io: &mut impl MetadataIo, observer: &dyn MediaObserver) -> io::Result<()> {
        let mut buffer = [0; 32 * 1024];
        for fat in self.fats {
            let mut cluster = self.first_free;
            let mut chains = self.chains.iter();
            let mut end = self.first_free;
            while cluster < self.next {
                observer.check()?;
                let at = fat + u64::from(cluster) * 4;
                let count = (self.next - cluster).min((buffer.len() / 4) as u32) as usize;
                for word in buffer[..count * 4].chunks_exact_mut(4) {
                    if cluster == end {
                        end = chains
                            .next()
                            .ok_or_else(|| invalid("missing FAT32 chain"))?
                            .end;
                    }
                    cluster += 1;
                    let link = if cluster == end {
                        self.links.get(&(cluster - 1)).copied().unwrap_or(EOC)
                    } else {
                        cluster
                    };
                    word.copy_from_slice(&link.to_le_bytes());
                }
                io.put(at, &buffer[..count * 4])?;
            }
            for (&from, &to) in self.links.range(..self.first_free) {
                observer.check()?;
                io.put(fat + u64::from(from) * 4, &to.to_le_bytes())?;
            }
        }
        for sector in [1, 7] {
            observer.check()?;
            io.put(self.offset + sector * SECTOR_SIZE, &self.info(self.next))?;
        }
        io.sync()?;
        for (at, bytes, before) in self.changes() {
            if before.is_some() {
                observer.check()?;
                io.put(at, bytes)?;
            }
        }
        io.sync()?;
        observer.check()
    }

    fn restore(&self, io: &mut impl MetadataIo) -> io::Result<()> {
        // The free suffix was checked in both mirrors. Its before-image is
        // implicit, so recovery space is independent of the WIM byte count.
        let mut result = Ok(());
        for (at, _, before) in self.changes() {
            if let Some(original) = before {
                result = result.and(io.put(at, original));
            }
        }
        for sector in [1, 7] {
            result = result.and(io.put(
                self.offset + sector * SECTOR_SIZE,
                &self.info(self.first_free),
            ));
        }
        let zeros = [0; 32 * 1024];
        for fat in self.fats {
            for (&from, _) in self.links.range(..self.first_free) {
                result = result.and(io.put(fat + u64::from(from) * 4, &EOC.to_le_bytes()));
            }
            let mut at = fat + u64::from(self.first_free) * 4;
            let mut remaining = u64::from(self.next - self.first_free) * 4;
            while remaining != 0 {
                let count = remaining.min(zeros.len() as u64) as usize;
                result = result.and(io.put(at, &zeros[..count]));
                remaining -= count as u64;
                at += count as u64;
            }
        }
        result.and(io.sync())
    }
}

trait MetadataIo {
    fn put(&mut self, at: u64, bytes: &[u8]) -> io::Result<()>;
    fn sync(&mut self) -> io::Result<()>;
}

impl MetadataIo for &File {
    fn put(&mut self, mut at: u64, bytes: &[u8]) -> io::Result<()> {
        write_all_at(self, bytes, &mut at)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

#[cfg(test)]
mod tests;
