use super::{WimFile, WimSink};
use crate::{MediaObserver, invalid};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

struct Pending {
    staging: PathBuf,
    final_path: PathBuf,
    linked: bool,
}

/// A fresh directory under a trusted, stable parent. The caller must prevent
/// changes to paths in the new directory. Requires regular-file hard links.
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
        let suffix = file
            .name
            .strip_prefix("install")
            .and_then(|s| s.strip_suffix(".swm"));
        if suffix.is_none_or(|s| !s.bytes().all(|b| b.is_ascii_digit()))
            || usize::from(file.part_number) != self.pending.len() + 1
        {
            return Err(invalid("invalid WIM staging name or sequence"));
        }
        if !self.owned {
            crate::check_new_media_path(&self.path)?;
            fs::create_dir(&self.path)?;
            self.owned = true;
        }
        let staging = self.path.join(format!("{}.partial", file.name));
        let writer = File::create_new(&staging)?;
        self.pending.push(Pending {
            staging,
            final_path: self.path.join(&file.name),
            linked: false,
        });
        Ok(writer)
    }

    fn finish(&mut self, file: &WimFile, writer: File) -> io::Result<()> {
        if writer.metadata()?.len() != file.size_bytes {
            return Err(invalid("staged WIM file length mismatch"));
        }
        writer.sync_all()
    }

    fn publish(&mut self) -> io::Result<()> {
        self.publish_checked(&())
    }

    fn publish_checked(&mut self, observer: &dyn MediaObserver) -> io::Result<()> {
        for part in self.pending.iter_mut().rev() {
            observer.check()?;
            fs::hard_link(&part.staging, &part.final_path)?;
            part.linked = true;
            fs::remove_file(&part.staging)?;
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
            let published = part.linked.then_some(part.final_path);
            for path in published.into_iter().chain([part.staging]) {
                if let Err(error) = fs::remove_file(path)
                    && error.kind() != io::ErrorKind::NotFound
                {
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
