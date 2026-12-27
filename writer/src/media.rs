use crate::copy_hybrid_image;
use flintusk_image::{
    DiskFormat, DiskLayout, InstallMode, IsoLayout, MediaObserver, MediaPhase, MediaProgress,
    WimDirectory, WimManifest, WindowsOptions, WindowsPlan, check_new_media_path,
    create_windows_image, detect_iso, inspect_media_image, open_media_source, plan_media_image,
    plan_windows_media, write_wim_split,
};
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// A regular-file request, not an authorization to open a device. `Image`
/// with no output plans a fresh volume without creating or resizing a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaOperation<'a> {
    Plan(&'a Path, WindowsOptions),
    Image {
        input: &'a Path,
        output: Option<&'a Path>,
        capacity: u64,
        format: DiskFormat,
        options: WindowsOptions,
    },
    Split(&'a Path, &'a Path, u64, [u8; 16]),
    Inspect(&'a Path),
    Hybrid(&'a Path, &'a Path),
}

#[derive(Debug, PartialEq, Eq)]
pub enum MediaOutcome {
    Windows {
        plan: WindowsPlan,
        request: InstallMode,
        layout: Option<DiskLayout>,
    },
    Split(WimManifest),
    Inspected(DiskLayout),
    Hybrid(u64),
}

impl MediaOperation<'_> {
    /// Use stable regular sources and trusted, exclusively controlled parents.
    /// Read-only operations report planning only. For writes, `Published` is
    /// emitted after the last host filename is in place, never for staging.
    /// At that point `Interrupted` is too late to cancel. Other observer
    /// errors are reported without removing the published output.
    pub fn run(self, observer: &mut dyn MediaObserver) -> io::Result<MediaOutcome> {
        let input = match self {
            Self::Image { input, .. }
            | Self::Plan(input, _)
            | Self::Inspect(input)
            | Self::Hybrid(input, _)
            | Self::Split(input, ..) => input,
        };
        if !matches!(
            self,
            Self::Image {
                output: Some(_),
                ..
            } | Self::Split(..)
        ) {
            observer.progress(MediaProgress {
                phase: MediaPhase::Planning,
                bytes: 0,
                total: None,
            });
        }
        observer.check()?;
        let mut source = open_media_source(input)?;
        // Reject a mode mismatch before creating even a private host file.
        // The builders still check the source independently before writing.
        match self {
            Self::Image {
                output: Some(_), ..
            } if detect_iso(&mut source)? != IsoLayout::Plain => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "image requires a plain ISO; use hybrid for an isohybrid copy",
                ));
            }
            Self::Hybrid(..) if detect_iso(&mut source)? != IsoLayout::Hybrid => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected an isohybrid image",
                ));
            }
            _ => {}
        }
        let result = match self {
            Self::Plan(_, options) => MediaOutcome::Windows {
                plan: plan_windows_media(&mut source, options)?,
                request: options.mode,
                layout: None,
            },
            Self::Image {
                output,
                capacity,
                format,
                options,
                ..
            } => {
                let plan = match output {
                    None => plan_media_image(&mut source, capacity, format, options)?,
                    Some(path) => new_image(path, observer, |file, stage| {
                        create_windows_image(&mut source, file, capacity, format, options, stage)
                    })?,
                };
                MediaOutcome::Windows {
                    plan: plan.contents,
                    request: options.mode,
                    layout: Some(plan.layout),
                }
            }
            Self::Inspect(_) => MediaOutcome::Inspected(inspect_media_image(&mut source)?),
            Self::Split(_, output, limit, guid) => {
                let mut sink = WimDirectory::new(output);
                let set = write_wim_split(&mut source, limit, guid, &mut sink, observer)?;
                MediaOutcome::Split(set)
            }
            Self::Hybrid(_, output) => {
                let bytes = new_image(output, observer, |file, stage| {
                    copy_hybrid(&mut source, file, stage)
                })?;
                MediaOutcome::Hybrid(bytes)
            }
        };
        if matches!(
            self,
            Self::Plan(..) | Self::Inspect(_) | Self::Image { output: None, .. }
        ) {
            observer.check()?;
        } else if let Err(error) = observer.check()
            && error.kind() != io::ErrorKind::Interrupted
        {
            return Err(io::Error::new(
                error.kind(),
                format!("published; progress failed: {error}"),
            ));
        }
        Ok(result)
    }
}

fn copy_hybrid(
    source: &mut File,
    target: &mut File,
    observer: &mut dyn MediaObserver,
) -> io::Result<u64> {
    let cancel = AtomicBool::new(false);
    let mut stopped = None;
    let result = copy_hybrid_image(source, target, &cancel, |progress| {
        observer.progress(MediaProgress {
            phase: progress.phase.into(),
            bytes: progress.bytes,
            total: progress.total,
        });
        if let Err(error) = observer.check() {
            stopped = Some(error);
            cancel.store(true, Ordering::Relaxed);
        }
    });
    if let Some(error) = stopped {
        if let Err(cause) = result {
            return Err(io::Error::new(
                error.kind(),
                format!("{error}; copy stopped: {cause}"),
            ));
        }
        return Err(error);
    }
    let bytes = result?;
    observer.progress(MediaProgress {
        phase: MediaPhase::Finalizing,
        bytes,
        total: Some(bytes),
    });
    observer.check()?;
    Ok(bytes)
}

// A FAT commit publishes files *inside* the private image. Defer the
// outward completion event until exclusive host publication also succeeds.
struct Staging<'a> {
    observer: &'a mut dyn MediaObserver,
    finalizing: Option<MediaProgress>,
}

impl MediaObserver for Staging<'_> {
    fn progress(&mut self, event: MediaProgress) {
        if event.phase == MediaPhase::Finalizing {
            self.finalizing = Some(event);
        }
        if event.phase != MediaPhase::Published {
            self.observer.progress(event);
        }
    }

    fn check(&self) -> io::Result<()> {
        self.observer.check()
    }
}

// The caller must exclusively control the parent: these checks are not atomic
// with a subsequent rename or unlink. Never trust the name across a callback.
#[cfg(unix)]
fn owned_staging(temp: tempfile::NamedTempFile) -> io::Result<tempfile::NamedTempFile> {
    use std::os::unix::fs::MetadataExt;
    let owned = temp.as_file().metadata().and_then(|handle| {
        let named = std::fs::symlink_metadata(temp.path())?;
        if named.is_file() && (named.dev(), named.ino()) == (handle.dev(), handle.ino()) {
            Ok(())
        } else {
            Err(io::Error::other("image staging path was replaced"))
        }
    });
    if let Err(error) = owned {
        // On Unix keep disarms the path-based destructor without touching the name.
        let _ = temp.keep();
        return Err(io::Error::other(format!(
            "{error}; staging ownership uncertain, automatic cleanup skipped"
        )));
    }
    Ok(temp)
}

fn new_image<T>(
    path: &Path,
    observer: &mut dyn MediaObserver,
    build: impl FnOnce(&mut File, &mut dyn MediaObserver) -> io::Result<T>,
) -> io::Result<T> {
    check_new_media_path(path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::Builder::new()
        .prefix(".flintusk-")
        .suffix(".partial")
        .tempfile_in(parent)?;
    let mut stage = Staging {
        observer,
        finalizing: None,
    };
    let result = build(temp.as_file_mut(), &mut stage).and_then(|value| {
        let progress = stage
            .finalizing
            .ok_or_else(|| io::Error::other("image not finalized"))?;
        temp.as_file().sync_all()?;
        check_new_media_path(path)?;
        stage.check()?;
        Ok((value, progress))
    });
    #[cfg(unix)]
    let temp = owned_staging(temp)?;
    let (error, temp) = match result {
        Ok((value, progress)) => match temp.persist_noclobber(path) {
            Ok(_) => {
                stage.observer.progress(MediaProgress {
                    phase: MediaPhase::Published,
                    ..progress
                });
                return Ok(value);
            }
            Err(error) => (error.error, error.file),
        },
        Err(error) => (error, temp),
    };
    #[cfg(unix)]
    let temp = owned_staging(temp)?;
    if let Err(cleanup) = temp.close() {
        return Err(io::Error::other(format!(
            "{error}; image cleanup failed; output state uncertain: {cleanup}"
        )));
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_mismatch_precedes_any_destination_access() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("source.iso");
        let output = dir.path().join("missing").join("target.img");
        let mut bytes = vec![0; 20 * 2048];
        bytes[16 * 2048..16 * 2048 + 7].copy_from_slice(b"\x01CD001\x01");
        bytes[17 * 2048..17 * 2048 + 7].copy_from_slice(b"\xffCD001\x01");
        std::fs::write(&input, &bytes).unwrap();
        let error = MediaOperation::Hybrid(&input, &output)
            .run(&mut ())
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        bytes[450] = 0x17;
        bytes[458] = 80;
        bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
        std::fs::write(&input, &bytes).unwrap();
        let error = MediaOperation::Image {
            input: &input,
            output: Some(&output),
            capacity: 66_581 * 512,
            format: DiskFormat::Volume,
            options: WindowsOptions::new([1; 16]),
        }
        .run(&mut ())
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
