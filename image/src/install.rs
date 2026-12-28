use crate::fat32::batch::{Batch, check_fresh_capacity};
use crate::fat32::names::Fat32Names;
use crate::iso::{
    IsoEntry, IsoFileExtents, boot_with_install, find_uefi_x64, find_windows_install_wim_extents,
};
use crate::transfer::{MediaObserver, Transfer, planning, with_position};
use crate::wim::output::PreparedSplit;
use crate::{DiskFormat, DiskLayout, IsoLayout, check_empty_media_file, detect_iso, invalid};
use std::fs::File;
use std::io::{self, Read, Seek};

pub const DEFAULT_PART_BYTES: u64 = 3_800_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallMode {
    /// Copy up to and including u32::MAX bytes; otherwise split at DEFAULT_PART_BYTES.
    Auto,
    /// Always serialize SWM, even when one part would suffice.
    Split(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsFiles {
    Install,
    WithBoot,
    Tree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowsOptions {
    pub guid: [u8; 16],
    pub mode: InstallMode,
    pub files: WindowsFiles,
    pub names: Fat32Names,
}

impl WindowsOptions {
    pub fn new(guid: [u8; 16]) -> Self {
        Self {
            guid,
            mode: InstallMode::Auto,
            files: WindowsFiles::Install,
            names: Fat32Names::Strict,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaEntry {
    /// Partition-relative display name only. Never a host path.
    pub path: String,
    pub size_bytes: u64,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsPlan {
    pub install_bytes: u64,
    pub split: bool,
    pub names: Fat32Names,
    pub entries: Vec<MediaEntry>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsImagePlan {
    pub layout: DiskLayout,
    pub contents: WindowsPlan,
}

struct Job {
    first: usize,
    source: IsoFileExtents,
    split: Option<Box<PreparedSplit>>,
}

struct Prepared {
    plan: WindowsPlan,
    jobs: Vec<Job>,
}

impl Prepared {
    fn new<R: Read + Seek>(source: &mut R, options: WindowsOptions) -> io::Result<Self> {
        match detect_iso(source)? {
            IsoLayout::Plain => {}
            IsoLayout::Hybrid => {
                return Err(invalid("hybrid ISO requires the explicit hybrid copy mode"));
            }
            IsoLayout::NotIso => return Err(invalid("expected an ISO9660 Windows source")),
        }
        let tree = (options.files == WindowsFiles::Tree)
            .then(|| crate::read_iso_tree(source))
            .transpose()?;
        let install = find_windows_install_wim_extents(source)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "missing ISO SOURCES/INSTALL.WIM")
        })?;
        let (split, limit) = match options.mode {
            InstallMode::Auto if install.size_bytes <= u64::from(u32::MAX) => (false, u64::MAX),
            InstallMode::Auto => (true, DEFAULT_PART_BYTES),
            InstallMode::Split(limit) if (1..=u64::from(u32::MAX)).contains(&limit) => {
                (true, limit)
            }
            InstallMode::Split(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "FAT32 part limit must be 1..=4294967295 bytes",
                ));
            }
        };
        let set = PreparedSplit::new(&mut install.reader(source)?, limit, options.guid)?;
        let mut result = Self {
            plan: WindowsPlan {
                install_bytes: install.size_bytes,
                split,
                names: options.names,
                entries: Vec::new(),
                total_bytes: 0,
            },
            jobs: Vec::new(),
        };
        if let Some(entries) = tree {
            let mut selected = false;
            for entry in entries {
                if entry.path == "SOURCES/INSTALL.WIM" {
                    if entry.file.as_ref() != Some(&install) {
                        return Err(invalid("inconsistent ISO installation selection"));
                    }
                    selected = true;
                } else if let Some(file) = entry.file {
                    result.copy_extents(entry.path, file)?;
                } else {
                    result.add(entry.path, None)?;
                }
            }
            if !selected {
                return Err(invalid("tree has no selected installation"));
            }
        } else {
            result.add("SOURCES".into(), None)?;
        }
        if options.files == WindowsFiles::WithBoot {
            let loader = find_uefi_x64(source)?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "missing x64 UEFI loader")
            })?;
            if loader.size_bytes == 0 {
                return Err(invalid("empty x64 UEFI loader"));
            }
            result.add("EFI".into(), None)?;
            result.add("EFI/BOOT".into(), None)?;
            result.copy("EFI/BOOT/BOOTX64.EFI".into(), loader)?;
            result.copy("SOURCES/BOOT.WIM".into(), boot_with_install(source)?)?;
        }
        let first = result.plan.entries.len();
        if split {
            for file in &set.manifest.parts {
                let name = file.name.to_ascii_uppercase();
                result.add(format!("SOURCES/{name}"), Some(file.size_bytes))?;
            }
        } else {
            result.add("SOURCES/INSTALL.WIM".into(), Some(install.size_bytes))?;
        }
        result.jobs.push(Job {
            first,
            source: install,
            split: split.then(|| Box::new(set)),
        });
        Ok(result)
    }

    fn add(&mut self, mut path: String, length: Option<u64>) -> io::Result<()> {
        let size_bytes = length.unwrap_or(0);
        if self.plan.names == Fat32Names::Strict {
            path.make_ascii_uppercase();
        }
        self.plan
            .names
            .validate(path.rsplit('/').next().unwrap_or_default())?;
        if size_bytes > u64::from(u32::MAX) {
            return Err(invalid("file exceeds the FAT32 size limit"));
        }
        self.plan.total_bytes = self
            .plan
            .total_bytes
            .checked_add(size_bytes)
            .ok_or_else(|| invalid("media output size overflows"))?;
        self.plan.entries.push(MediaEntry {
            path,
            size_bytes,
            is_dir: length.is_none(),
        });
        Ok(())
    }

    fn copy(&mut self, path: String, input: IsoEntry) -> io::Result<()> {
        self.copy_extents(
            path,
            IsoFileExtents {
                size_bytes: input.size_bytes,
                extents: vec![input],
            },
        )
    }

    fn copy_extents(&mut self, path: String, source: IsoFileExtents) -> io::Result<()> {
        let first = self.plan.entries.len();
        self.add(path, Some(source.size_bytes))?;
        self.jobs.push(Job {
            first,
            source,
            split: None,
        });
        Ok(())
    }

    fn stage<R: Read + Seek>(
        &self,
        source: &mut R,
        batch: &Batch<'_>,
        transfer: &mut Transfer<'_>,
    ) -> io::Result<()> {
        let mut buffer = [0; 64 * 1024];
        for job in &self.jobs {
            transfer.observer.check()?;
            let mut reader = job.source.reader(source)?;
            if let Some(split) = &job.split {
                for i in 0..split.manifest.parts.len() {
                    let mut writer = batch.writer(job.first + i)?;
                    split.write_part(i, &mut reader, &mut writer, transfer)?;
                    batch.finish(writer)?;
                }
            } else {
                let mut writer = batch.writer(job.first)?;
                let mut remaining = job.source.size_bytes;
                while remaining != 0 {
                    transfer.observer.check()?;
                    let count = remaining.min(buffer.len() as u64) as usize;
                    reader.read_exact(&mut buffer[..count])?;
                    transfer.send(&mut writer, &buffer[..count])?;
                    remaining -= count as u64;
                }
                transfer.flush(&mut writer)?;
                batch.finish(writer)?;
            }
        }
        Ok(())
    }
}

/// Check the default installer plan first. Only retry a part-size failure,
/// using the largest file FAT32 can store. No output is created.
pub fn recommend_install_mode<R: Read + Seek>(source: &mut R) -> io::Result<InstallMode> {
    // Planning needs a nonzero GUID but never serializes it.
    let mut options = WindowsOptions::new([1; 16]);
    match plan_windows_media(source, options) {
        Ok(_) => return Ok(InstallMode::Auto),
        Err(e)
            if e.get_ref()
                .is_some_and(|cause| cause.is::<crate::wim::PartLimit>()) => {}
        Err(e) => return Err(e),
    }
    options.mode = InstallMode::Split(u64::from(u32::MAX));
    plan_windows_media(source, options)?;
    Ok(options.mode)
}

/// Read-only logical output inventory for a plain ISO. Hybrid images require
/// explicit byte-copy mode. Does not examine a destination.
/// Like installation, restores the outer ISO cursor on every return.
pub fn plan_windows_media<R: Read + Seek>(
    source: &mut R,
    options: WindowsOptions,
) -> io::Result<WindowsPlan> {
    with_position(source, |source| {
        let plan = Prepared::new(source, options)?.plan;
        crate::fat32::batch::validate_names(&plan.entries, options.names)?;
        Ok(plan)
    })
}

/// Install into a FAT32 partition created by `format_fat32`. Offset and
/// capacity are bytes. Keep the ISO stable and distinct from the regular
/// file. Exclusively control the destination, its length and access flags.
/// Failed transfers may change free bytes but never link them. A failed
/// publication carries a `Fat32CommitError` inside the I/O error.
/// Recovery assumes working I/O, not power-loss atomicity.
pub fn install_windows_media<R: Read + Seek>(
    source: &mut R,
    file: &File,
    offset: u64,
    capacity: u64,
    options: WindowsOptions,
    observer: &mut dyn MediaObserver,
) -> io::Result<WindowsPlan> {
    planning(observer)?;
    let prepared = with_position(source, |source| Prepared::new(source, options))?;
    observer.check()?;
    let batch = Batch::prepare(
        file,
        offset,
        capacity,
        &prepared.plan.entries,
        options.names,
    )?;
    execute(source, prepared, batch, observer)
}

fn execute<R: Read + Seek>(
    source: &mut R,
    prepared: Prepared,
    batch: Batch<'_>,
    observer: &mut dyn MediaObserver,
) -> io::Result<WindowsPlan> {
    let mut transfer = Transfer::new(observer, prepared.plan.total_bytes)?;
    with_position(source, |source| {
        prepared.stage(source, &batch, &mut transfer)
    })?;
    transfer.finalize()?;
    batch.publish(transfer.observer)?;
    transfer.published();
    Ok(prepared.plan)
}

fn prepare_image<R: Read + Seek>(
    source: &mut R,
    capacity: u64,
    format: DiskFormat,
    options: WindowsOptions,
) -> io::Result<(DiskLayout, Prepared)> {
    let layout = DiskLayout::new(capacity, format)?;
    let prepared = with_position(source, |source| Prepared::new(source, options))?;
    check_fresh_capacity(
        &prepared.plan.entries,
        options.names,
        layout.partition_bytes,
    )?;
    Ok((layout, prepared))
}

/// Include partition, cluster and directory overhead for a fresh volume.
pub fn plan_media_image<R: Read + Seek>(
    source: &mut R,
    capacity: u64,
    format: DiskFormat,
    options: WindowsOptions,
) -> io::Result<WindowsImagePlan> {
    let (layout, prepared) = prepare_image(source, capacity, format, options)?;
    Ok(WindowsImagePlan {
        layout,
        contents: prepared.plan,
    })
}

/// Build only in a fresh, empty, exclusively owned regular staging file.
/// The source must be stable and distinct. Discard staging on any error;
/// the caller controls publication of the completed file to the host.
pub fn create_windows_image<R: Read + Seek>(
    source: &mut R,
    file: &mut File,
    capacity: u64,
    format: DiskFormat,
    options: WindowsOptions,
    observer: &mut dyn MediaObserver,
) -> io::Result<WindowsImagePlan> {
    planning(observer)?;
    check_empty_media_file(file)?;
    let (layout, prepared) = prepare_image(source, capacity, format, options)?;
    observer.check()?;
    layout.initialize(file)?;
    observer.check()?;
    let batch = Batch::prepare(
        file,
        layout.partition_offset,
        layout.partition_bytes,
        &prepared.plan.entries,
        options.names,
    )?;
    let contents = execute(source, prepared, batch, observer)?;
    Ok(WindowsImagePlan { layout, contents })
}
