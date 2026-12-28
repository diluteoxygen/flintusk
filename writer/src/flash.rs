//! One-shot, interactive raw transfers. A presentation row is not a capability.
use crate::pipeline::write_checked;
use crate::workflow::WriteFlow;
use crate::{Options, Progress};
use flintusk_core::{Confirmation, Device};
use flintusk_image::{
    IsoLayout, MediaPhase, MediaProgress, RawImage, detect_iso, inspect_media_image,
    open_flash_source, validate_iso_volume,
};
use flintusk_platform::{HostDevices, HostTarget, RawDevice, WRITE_BLOCKER};
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(ErrorKind::Interrupted, "cancelled"));
    }
    Ok(())
}

#[derive(PartialEq)]
struct Stamp {
    bytes: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Stamp {
    fn read(meta: Metadata) -> io::Result<Self> {
        if !meta.is_file() || meta.len() < 1024 || !meta.len().is_multiple_of(512) {
            return Err(invalid(
                "expected a regular image of whole 512-byte sectors",
            ));
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(unix)]
        if meta.nlink() != 1 {
            return Err(invalid("source must have exactly one link"));
        }
        Ok(Self {
            bytes: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

#[cfg(any(windows, test))]
#[derive(PartialEq)]
#[repr(C)]
struct FileIdentity {
    volume: u64,
    id: [u8; 16],
}

#[cfg(windows)]
fn windows_identity(file: &File) -> io::Result<FileIdentity> {
    use std::os::windows::io::{AsRawHandle, RawHandle};

    #[cfg(test)]
    if let Some(result) = tests::IDENTITY_QUERY.with_borrow(|query| query.as_ref().map(|f| f(file)))
    {
        return result;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            handle: RawHandle,
            class: i32,
            buffer: *mut FileIdentity,
            size: u32,
        ) -> i32;
    }

    const FILE_ID_INFO_CLASS: i32 = 18;
    let mut identity = FileIdentity {
        volume: 0,
        id: [0; 16],
    };
    // SAFETY: file owns the live handle and the buffer matches FILE_ID_INFO.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_ID_INFO_CLASS,
            &mut identity,
            size_of::<FileIdentity>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(identity)
}

#[cfg(test)]
type IdentityQuery = Box<dyn Fn(&File) -> io::Result<FileIdentity>>;

struct Source {
    #[cfg(test)]
    identity: Option<IdentityQuery>,
    file: File,
    path: PathBuf,
    stamp: Stamp,
    hash: blake3::Hasher,
    gpt: bool,
}

fn layout(file: &mut File, path: &Path, bytes: u64) -> io::Result<bool> {
    let mut header = [0; 1024];
    file.read_exact(&mut header)?;
    file.rewind()?;
    for magic in [
        &b"\x1f\x8b"[..],
        b"\xfd7zXZ\0",
        b"BZh",
        b"\x28\xb5\x2f\xfd",
        b"PK",
        b"7z\xbc\xaf\x27\x1c",
        b"Rar!",
        b"MSWIM\0",
        b"QFI\xfb",
        b"vhdxfile",
    ] {
        if header.starts_with(magic) {
            return Err(invalid("extract or convert the image before flashing"));
        }
    }
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let hybrid = match (extension.as_str(), detect_iso(file)?) {
        ("img" | "raw", IsoLayout::NotIso) if header[510..512] == [0x55, 0xaa] => false,
        ("img" | "raw" | "iso", IsoLayout::Hybrid) => {
            validate_iso_volume(file)?;
            true
        }
        _ => return Err(invalid("expected a partitioned raw image or a hybrid ISO")),
    };
    let table = &header[446..510];
    if &header[512..520] == b"EFI PART" || table.chunks_exact(16).any(|e| e[4] == 0xee) {
        let disk = inspect_media_image(file)?;
        if !matches!(disk.format, flintusk_image::DiskFormat::Gpt { .. }) {
            return Err(invalid("inconsistent GPT metadata"));
        }
        return Ok(true);
    }
    if !hybrid {
        let mut ranges = Vec::new();
        for entry in table.chunks_exact(16).filter(|e| e.iter().any(|&b| b != 0)) {
            let start = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as u64;
            let count = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as u64;
            let end = start + count;
            if !matches!(entry[0], 0 | 0x80)
                || matches!(entry[4], 0 | 5 | 0x0f | 0x85)
                || start == 0
                || count == 0
                || end > bytes / 512
                || ranges.iter().any(|&(a, b)| start < b && a < end)
            {
                return Err(invalid("invalid or unsupported MBR partition extent"));
            }
            ranges.push((start, end));
        }
        if ranges.is_empty() {
            return Err(invalid("boot signature without a partition table"));
        }
    }
    Ok(false)
}

impl Source {
    fn open(path: &Path, cancel: &AtomicBool) -> io::Result<Self> {
        check_cancel(cancel)?;
        let mut file = open_flash_source(path)?;
        let stamp = Stamp::read(file.metadata()?)?;
        let gpt = layout(&mut file, path, stamp.bytes)?;
        let mut source = Self {
            #[cfg(test)]
            identity: None,
            file,
            path: path.to_owned(),
            stamp,
            hash: blake3::Hasher::new(),
            gpt,
        };
        source.hash = source.digest(cancel)?;
        Ok(source)
    }

    fn check(&self) -> io::Result<()> {
        if Stamp::read(self.file.metadata()?)? != self.stamp
            || Stamp::read(fs::symlink_metadata(&self.path)?)? != self.stamp
        {
            return Err(invalid("source changed during operation"));
        }
        #[cfg(test)]
        if let Some(query) = &self.identity {
            return self.check_identity(query);
        }
        #[cfg(windows)]
        self.check_identity(windows_identity)?;
        Ok(())
    }

    #[cfg(any(windows, test))]
    fn check_identity(&self, query: impl Fn(&File) -> io::Result<FileIdentity>) -> io::Result<()> {
        let reopened = open_flash_source(&self.path)?;
        let retained = query(&self.file)?;
        let current = query(&reopened)?;
        if retained.id == [0; 16] || retained.volume == 0 || retained != current {
            return Err(invalid("source identity changed or unavailable"));
        }
        Ok(())
    }

    fn digest(&mut self, cancel: &AtomicBool) -> io::Result<blake3::Hasher> {
        self.check()?;
        self.file.rewind()?;
        let mut remaining = self.stamp.bytes;
        let mut buffer = vec![0; 1024 * 1024];
        let mut hash = blake3::Hasher::new();
        while remaining > 0 {
            check_cancel(cancel)?;
            let n = remaining.min(buffer.len() as u64) as usize;
            self.file.read_exact(&mut buffer[..n])?;
            hash.update(&buffer[..n]);
            remaining -= n as u64;
        }
        self.file.rewind()?;
        self.check()?;
        Ok(hash)
    }

    fn recheck(&mut self, cancel: &AtomicBool) -> io::Result<()> {
        if self.digest(cancel)?.finalize() != self.hash.finalize() {
            return Err(invalid("source content changed; select again"));
        }
        Ok(())
    }

    fn capacity(&self, target: &Device) -> io::Result<()> {
        let size = self.stamp.bytes;
        if target.size_bytes != size
            && (self.gpt || size.checked_next_multiple_of(4096) != Some(target.size_bytes))
        {
            return Err(invalid(
                "image must fill target; refusing truncation or stale backup partition metadata",
            ));
        }
        Ok(())
    }
}

pub struct Prepared {
    source: Source,
    target: HostTarget,
}

impl Prepared {
    pub fn new(path: &Path, id: &str, cancel: &AtomicBool) -> io::Result<Self> {
        check_cancel(cancel)?;
        if let Some(reason) = WRITE_BLOCKER {
            return Err(io::Error::new(ErrorKind::Unsupported, reason));
        }
        let source = Source::open(path, cancel)?;
        check_cancel(cancel)?;
        let target = HostDevices.select_usb(id)?;
        source.capacity(target.device())?;
        Ok(Self { source, target })
    }

    pub fn device(&self) -> &Device {
        self.target.device()
    }

    pub fn bytes(&self) -> u64 {
        self.source.stamp.bytes
    }

    pub fn execute(
        self,
        size: &str,
        label: &str,
        cancel: &AtomicBool,
        progress: impl FnMut(Progress) -> io::Result<()>,
    ) -> io::Result<u64> {
        let device = self.device().clone();
        execute(
            self.source,
            &device,
            size,
            label,
            cancel,
            || self.target.open_cancellable(size, label, cancel),
            progress,
        )
    }
}

// A failed first write can already have changed media, even without progress.
struct Tracked<T> {
    raw: T,
    attempted: bool,
}

impl<T: Read> Read for Tracked<T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.raw.read(bytes)
    }
}

impl<T: Write> Write for Tracked<T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.attempted = true;
        self.raw.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.raw.flush()
    }
}

impl<T: Seek> Seek for Tracked<T> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.raw.seek(pos)
    }
}

impl<T: RawDevice> RawDevice for Tracked<T> {
    fn device(&self) -> &Device {
        self.raw.device()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.raw.sync_all()
    }
}

fn execute<T: RawDevice>(
    mut source: Source,
    device: &Device,
    size: &str,
    label: &str,
    cancel: &AtomicBool,
    open: impl FnOnce() -> io::Result<T>,
    mut progress: impl FnMut(Progress) -> io::Result<()>,
) -> io::Result<u64> {
    check_cancel(cancel)?;
    source.capacity(device)?;
    let bytes = source.stamp.bytes;
    let confirmed = Confirmation::new(std::slice::from_ref(device), &device.id, size, label)
        .map_err(|e| io::Error::new(ErrorKind::PermissionDenied, e))?;
    let mut flow = WriteFlow::default();
    flow.select_source(RawImage {
        size_bytes: bytes.try_into().map_err(io::Error::other)?,
    })
    .map_err(io::Error::other)?;
    flow.select_target(device.clone())
        .map_err(io::Error::other)?;
    flow.confirm(&device.id, label, device.size_bytes)
        .map_err(io::Error::other)?;
    source.recheck(cancel)?;
    check_cancel(cancel)?;
    let raw = open()?;
    confirmed
        .recheck(std::slice::from_ref(raw.device()))
        .map_err(|e| io::Error::new(ErrorKind::PermissionDenied, e))?;
    let attempt = flow
        .begin(|_| Ok(Some(raw.device().clone())))
        .map_err(io::Error::other)?;
    check_cancel(cancel)?;
    raw.check_source(&source.file)?;
    let (logical, physical) = raw.sector_sizes()?;
    if logical != 512
        || !matches!(physical, 512 | 4096)
        || bytes.checked_next_multiple_of(u64::from(physical)) != Some(device.size_bytes)
    {
        return Err(invalid(
            "unsupported geometry or unsafe final sector padding",
        ));
    }
    source.recheck(cancel)?;
    let padding = (device.size_bytes - bytes) as usize;
    let expected = source.hash.update(&[0; 4096][..padding]).finalize();
    let mut target = Tracked {
        raw,
        attempted: false,
    };
    let mut display_error = None;
    let result = write_checked(
        &mut source.file,
        &mut target,
        Options {
            expected_bytes: Some(bytes),
            alignment: physical as usize,
            ..Options::default()
        },
        cancel,
        |event| {
            let update = MediaProgress {
                phase: event.phase.into(),
                bytes: event.bytes,
                total: event.total,
            };
            if let Err(error) = flow
                .progress(attempt, update)
                .map_err(io::Error::other)
                .and_then(|()| progress(event))
            {
                display_error = Some(error);
                cancel.store(true, Ordering::Release);
            }
        },
        expected,
    );
    let result = match (result, display_error) {
        (Err(e), _) if e.kind() != ErrorKind::Interrupted => Err(e),
        (_, Some(e)) => Err(io::Error::other(format!("progress reporting failed: {e}"))),
        (other, None) => other,
    };
    result
        .and_then(|written| {
            check_cancel(cancel)?;
            source.check()?;
            for phase in [MediaPhase::Finalizing, MediaPhase::Published] {
                flow.progress(
                    attempt,
                    MediaProgress {
                        phase,
                        bytes: written,
                        total: Some(bytes),
                    },
                )
                .map_err(io::Error::other)?;
            }
            Ok(written)
        })
        .map_err(|error| {
            if target.attempted {
                io::Error::new(error.kind(), format!("target may be incomplete: {error}"))
            } else {
                error
            }
        })
}

#[cfg(test)]
mod tests;
