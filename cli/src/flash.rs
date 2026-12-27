use super::device_line;
use flintusk_core::Device;
use flintusk_image::{IsoLayout, detect_iso, open_media_source};
use flintusk_platform::{LinuxDevices, RawDevice};
use flintusk_writer::{Options, write_image};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead, IsTerminal, Read, Seek, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::AtomicBool;

fn reject(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[derive(PartialEq)]
struct Source {
    bytes: u64,
    changed: (i64, i64),
}

impl Source {
    fn snapshot(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.len() == 0
            || !meta.len().is_multiple_of(512)
        {
            return Err(reject(
                "expected a nonempty, single-link image of whole 512-byte sectors",
            ));
        }
        Ok(Self {
            bytes: meta.len(),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    fn check(&self, file: &File) -> io::Result<()> {
        if *self != Self::snapshot(file)? {
            return Err(reject("source changed during operation"));
        }
        Ok(())
    }
}

fn source(path: &Path) -> io::Result<(File, Source)> {
    let mut file = open_media_source(path)?;
    let info = Source::snapshot(&file)?;
    let mut sector = [0; 512];
    file.read_exact(&mut sector)?;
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
        if sector.starts_with(magic) {
            return Err(reject("extract or convert the image before flashing"));
        }
    }
    let ext = path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    match (ext.as_str(), detect_iso(&mut file)?) {
        ("img" | "raw", IsoLayout::NotIso) if sector[510..] == [0x55, 0xaa] => (),
        ("iso" | "img" | "raw", IsoLayout::Hybrid) => (),
        _ => {
            return Err(reject(
                "expected a raw .img or .raw with a boot signature, or a hybrid ISO",
            ));
        }
    }
    Ok((file, info))
}

pub fn run(path: &Path, id: &OsStr) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut out = io::stderr().lock();
    if !input.is_terminal() || !out.is_terminal() {
        return Err(reject("flash requires a terminal on stdin and stderr"));
    }
    let id = id.to_str().ok_or_else(|| reject("invalid device ID"))?;
    let (mut file, info) = source(path)?;
    let selected = LinuxDevices.select_usb(id)?;
    let device = selected.device().clone();
    writeln!(out, "Source: {path:?} ({} bytes)", info.bytes)?;
    transfer(
        &mut file,
        &info,
        &device,
        &mut input,
        &mut out,
        |size, label| selected.open(size, label),
    )
}

fn answer(input: &mut impl BufRead, out: &mut impl Write, prompt: &str) -> io::Result<String> {
    write!(out, "{prompt}: ")?;
    out.flush()?;
    let mut line = String::new();
    input.take(4096).read_line(&mut line)?;
    if line.pop() != Some('\n') || line.is_empty() {
        return Err(reject("confirmation cancelled"));
    }
    Ok(line)
}

fn transfer<T: RawDevice>(
    file: &mut File,
    info: &Source,
    device: &Device,
    input: &mut impl BufRead,
    out: &mut impl Write,
    open: impl FnOnce(&str, &str) -> io::Result<T>,
) -> io::Result<()> {
    writeln!(out, "Target: {}", device_line(device))?;
    if let Some(reason) = device.refusal() {
        return Err(reject(&reason.to_string()));
    }
    if device.label.trim().is_empty() || device.label.contains(char::is_control) {
        return Err(reject("cannot confirm this device label"));
    }
    if info.bytes > device.size_bytes {
        return Err(reject("image does not fit target"));
    }
    writeln!(
        out,
        "This will destroy data on the target. Enter a blank line to cancel."
    )?;
    let size = answer(input, out, "Type the exact target size in bytes")?;
    let label = answer(input, out, "Type the exact target label without quotes")?;
    if size != device.size_bytes.to_string() || label != device.label {
        return Err(reject("target confirmation did not match"));
    }
    info.check(file)?;
    let mut raw = open(&size, &label)?;
    if raw.device() != device {
        return Err(reject("target changed during authorization"));
    }
    info.check(file)?;
    let options = Options {
        expected_bytes: Some(info.bytes),
        ..Options::default()
    };
    let written = write_image(
        &mut *file,
        &mut raw,
        options,
        &AtomicBool::new(false),
        |progress| {
            // A failed progress display must not interrupt an in-flight write.
            let _ = write!(
                out,
                "\r{:?}: {}/{} bytes",
                progress.phase, progress.bytes, info.bytes
            );
        },
    )
    .and_then(|written| {
        info.check(file)?;
        Ok(written)
    })
    .map_err(|error| io::Error::new(error.kind(), format!("target may be incomplete: {error}")))?;
    writeln!(out, "\nVerified {written} bytes.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::SeekFrom;
    use std::os::unix::fs::symlink;

    struct Target(Device, File);

    impl Read for Target {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.1.read(buf)
        }
    }

    impl Write for Target {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.1.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.1.flush()
        }
    }

    impl Seek for Target {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.1.seek(pos)
        }
    }

    impl RawDevice for Target {
        fn device(&self) -> &Device {
            &self.0
        }

        fn sync_all(&self) -> io::Result<()> {
            self.1.sync_all()
        }
    }

    fn device() -> Device {
        Device {
            id: "fixture".into(),
            label: "USB A".into(),
            size_bytes: 1024,
            removable: true,
            system: false,
            mounted: false,
            unavailable: None,
        }
    }

    fn sector() -> [u8; 512] {
        let mut bytes = [7; 512];
        bytes[510..].copy_from_slice(&[0x55, 0xaa]);
        bytes
    }

    #[test]
    fn rejects_links_empty_files_and_disguised_archives() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        fs::write(&path, [])?;
        assert!(source(&path).is_err());
        fs::write(&path, [0; 512])?;
        assert!(source(&path).is_err());
        let mut compressed = sector();
        compressed[..2].copy_from_slice(&[0x1f, 0x8b]);
        fs::write(&path, compressed)?;
        assert!(source(&path).is_err());
        fs::write(&path, sector())?;
        let link = dir.path().join("linked.img");
        symlink(&path, &link)?;
        assert!(source(&link).is_err());
        fs::hard_link(&path, dir.path().join("copy.img"))?;
        assert!(source(&path).is_err());
        Ok(())
    }

    #[test]
    fn bad_confirmation_or_changed_source_never_opens_target() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        fs::write(&path, sector())?;
        let (mut file, info) = source(&path)?;
        let mut refused = |selected: Device, mut input: &[u8]| {
            assert!(
                transfer(
                    &mut file,
                    &info,
                    &selected,
                    &mut input,
                    &mut Vec::new(),
                    |_, _| -> io::Result<Target> { panic!("target was opened") }
                )
                .is_err()
            );
        };
        for answer in ["", "\n", "1024\nUSB A", "1024\nUSB A \n", "01024\nUSB A\n"] {
            refused(device(), answer.as_bytes());
        }
        refused(
            Device {
                size_bytes: 511,
                ..device()
            },
            b"511\nUSB A\n",
        );
        refused(
            Device {
                mounted: true,
                ..device()
            },
            b"1024\nUSB A\n",
        );
        fs::write(&path, [])?;
        refused(device(), b"1024\nUSB A\n");
        Ok(())
    }

    #[test]
    fn checks_opened_target_then_writes_and_verifies() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("disk.img");
        fs::write(&path, sector())?;
        let (mut file, info) = source(&path)?;
        let mut output = tempfile::tempfile()?;
        let mut log = Vec::new();
        for changed in [true, false] {
            let result = transfer(
                &mut file,
                &info,
                &device(),
                &mut &b"1024\nUSB A\n"[..],
                &mut log,
                |size, label| {
                    assert_eq!((size, label), ("1024", "USB A"));
                    let mut selected = device();
                    if changed {
                        selected.id = "different".into();
                    }
                    Ok(Target(selected, output.try_clone()?))
                },
            );
            if changed {
                assert!(result.is_err());
                assert_eq!(output.metadata()?.len(), 0);
            } else {
                result?;
            }
        }
        output.rewind()?;
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes)?;
        assert_eq!(bytes, sector());
        assert!(log.ends_with(b"Verified 512 bytes.\n"));
        Ok(())
    }
}
