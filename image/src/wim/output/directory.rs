use super::super::{HEADER_SIZE, LOOKUP_RECORD_SIZE, MAX_SPLIT_PLACEMENTS, install_filename};
use super::{WimFile, WimSink};
use crate::{MediaObserver, WimHeader, invalid, open_media_source, read_wim_header};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

type Serialized = ([u8; HEADER_SIZE], u32);

struct Pending {
    part: WimFile,
    owner: File,
    staging: PathBuf,
    final_path: PathBuf,
    staged: bool,
    linked: bool,
    finished: Option<(WimHeader, Serialized)>,
}

#[cfg(unix)]
fn identity(file: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn identity(file: &File) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the borrowed handle, and info is writable for this call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), index))
}

#[cfg(not(any(unix, windows)))]
fn identity(_: &File) -> io::Result<(u64, u64)> {
    Err(io::ErrorKind::Unsupported.into())
}

impl Pending {
    fn check_owner(&self, path: &Path) -> io::Result<()> {
        if identity(&open_media_source(path)?)? != identity(&self.owner)? {
            return Err(invalid(
                "WIM output path no longer identifies the staged file",
            ));
        }
        Ok(())
    }

    // This guards against accidental metadata damage during staging and publication.
    // It does not authenticate payloads or replace WIM resource digest verification.
    fn lookup_crc(&self, header: &WimHeader, observer: &dyn MediaObserver) -> io::Result<u32> {
        let mut file = &self.owner;
        let mut remaining = header.lookup_table.stored_size;
        if remaining > MAX_SPLIT_PLACEMENTS * LOOKUP_RECORD_SIZE as u64 {
            return Err(invalid("staged WIM lookup exceeds the record limit"));
        }
        file.seek(SeekFrom::Start(header.lookup_table.offset))?;
        let mut crc = crc32fast::Hasher::new();
        let mut buffer = [0; 8192];
        while remaining != 0 {
            observer.check()?;
            let count = remaining.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..count])?;
            crc.update(&buffer[..count]);
            remaining -= count as u64;
        }
        Ok(crc.finalize())
    }

    fn serialized(
        &self,
        header: &WimHeader,
        observer: &dyn MediaObserver,
    ) -> io::Result<Serialized> {
        let mut file = &self.owner;
        let mut bytes = [0; HEADER_SIZE];
        file.rewind()?;
        file.read_exact(&mut bytes)?;
        Ok((bytes, self.lookup_crc(header, observer)?))
    }

    fn check_ready(&self, path: &Path, observer: &dyn MediaObserver) -> io::Result<()> {
        let Some((header, expected)) = &self.finished else {
            return Err(invalid("unfinished WIM part"));
        };
        if self.owner.metadata()?.len() != self.part.size_bytes
            || self.serialized(header, observer)? != *expected
        {
            return Err(invalid("incomplete or changed staged WIM file"));
        }
        self.check_owner(path)
    }

    fn unlink(&self, path: &Path) -> io::Result<()> {
        self.check_owner(path)?;
        fs::remove_file(path)
    }
}

/// A fresh directory under a trusted, stable parent. The caller must prevent
/// changes to paths in the new directory: identity checks cannot make unlink
/// conditional against concurrent renames. Requires regular-file hard links
/// and holds one open file per staged part through publication or rollback.
/// Publication is no-clobber, last part first, not atomic across the set.
/// Crashes can leave a directory containing `.partial` files or siblings.
pub struct WimDirectory {
    path: PathBuf,
    owned: bool,
    pending: Vec<Pending>,
}

impl WimDirectory {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_owned(),
            owned: false,
            pending: Vec::new(),
        }
    }
}

impl WimSink for WimDirectory {
    type Writer = File;

    fn stage(&mut self, file: &WimFile) -> io::Result<File> {
        if usize::from(file.part_number) != self.pending.len() + 1
            || file.name != install_filename(file.part_number)
            || self
                .pending
                .last()
                .is_some_and(|part| part.finished.is_none())
        {
            return Err(invalid("invalid WIM staging name or sequence"));
        }
        if !self.owned {
            crate::check_new_media_path(&self.path)?;
            fs::create_dir(&self.path)?;
            self.owned = true;
        }
        let staging = self.path.join(format!("{}.partial", file.name));
        let owner = File::create_new(&staging)?;
        let writer = owner.try_clone();
        self.pending.push(Pending {
            part: file.clone(),
            owner,
            staging,
            final_path: self.path.join(&file.name),
            staged: true,
            linked: false,
            finished: None,
        });
        writer
    }

    fn finish(&mut self, file: &WimFile, writer: File) -> io::Result<()> {
        let Some(pending) = self.pending.last_mut() else {
            return Err(invalid("no staged WIM file"));
        };
        if pending.finished.is_some()
            || &pending.part != file
            || identity(&writer)? != identity(&pending.owner)?
            || writer.metadata()?.len() != file.size_bytes
        {
            return Err(invalid("staged WIM file identity or length mismatch"));
        }
        writer.sync_all()?;
        let header = read_wim_header(&mut &writer)?;
        if header.part_number != file.part_number {
            return Err(invalid("incorrect staged WIM part number"));
        }
        let actual = pending.serialized(&header, &())?;
        pending.finished = Some((header, actual));
        Ok(())
    }

    fn finish_serialized(
        &mut self,
        file: &WimFile,
        writer: File,
        expected: Serialized,
    ) -> io::Result<()> {
        self.finish(file, writer)?;
        let pending = self
            .pending
            .last_mut()
            .ok_or_else(|| invalid("missing WIM part"))?;
        if pending
            .finished
            .as_ref()
            .is_none_or(|(_, actual)| *actual != expected)
        {
            pending.finished = None;
            return Err(invalid(
                "staged WIM metadata differs from serialized output",
            ));
        }
        Ok(())
    }

    fn publish(&mut self) -> io::Result<()> {
        self.publish_checked(&())
    }

    fn publish_checked(&mut self, observer: &dyn MediaObserver) -> io::Result<()> {
        let Some((first, _)) = self.pending.first().and_then(|p| p.finished.as_ref()) else {
            return Err(invalid("no completed WIM files to publish"));
        };
        if usize::from(first.total_parts) != self.pending.len()
            || self.pending.iter().any(|p| {
                p.finished.as_ref().is_none_or(|(header, _)| {
                    header.guid != first.guid
                        || header.total_parts != first.total_parts
                        || header.image_count != first.image_count
                })
            })
        {
            return Err(invalid("inconsistent staged WIM set"));
        }
        for index in (0..self.pending.len()).rev() {
            observer.check()?;
            if index == 0 {
                for sibling in &self.pending[1..] {
                    sibling.check_ready(&sibling.final_path, observer)?;
                }
            }
            let part = &self.pending[index];
            part.check_ready(&part.staging, observer)?;
            if index == 0 {
                // Lookup callbacks can change a sibling or the first header
                // after it was read. Recheck the set without further callbacks.
                for sibling in &self.pending[1..] {
                    sibling.check_ready(&sibling.final_path, &())?;
                }
                part.check_ready(&part.staging, &())?;
            }
            let part = &mut self.pending[index];
            fs::hard_link(&part.staging, &part.final_path)?;
            part.linked = true;
            part.check_owner(&part.final_path)?;
            part.unlink(&part.staging)?;
            part.staged = false;
        }
        // Once the first part is visible, readers can use the complete split.
        self.owned = false;
        self.pending.clear();
        Ok(())
    }

    fn abandon(&mut self) -> io::Result<()> {
        if !self.owned {
            return Ok(());
        }
        let mut failure = None;
        for part in self.pending.drain(..) {
            let published = part.linked.then_some(&part.final_path);
            let staging = part.staged.then_some(&part.staging);
            for path in published.into_iter().chain(staging) {
                if let Err(error) = part.unlink(path) {
                    failure.get_or_insert(error);
                }
            }
        }
        self.owned = false;
        if let Err(error) = fs::remove_dir(&self.path) {
            failure.get_or_insert(error);
        }
        failure.map_or(Ok(()), Err)
    }
}
