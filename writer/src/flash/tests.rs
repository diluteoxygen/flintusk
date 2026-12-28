use super::*;
use crate::Phase;
use std::cell::Cell;

#[path = "../../../image/tests/support/iso.rs"]
mod disc;

struct Target {
    device: Device,
    file: File,
    independent: bool,
    #[cfg(windows)]
    writes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    sectors: (u32, u32),
}

impl Read for Target {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl Write for Target {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        #[cfg(windows)]
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.file.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for Target {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

impl RawDevice for Target {
    fn device(&self) -> &Device {
        &self.device
    }
    fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }
    fn check_source(&self, _: &File) -> io::Result<()> {
        if !self.independent {
            return Err(invalid("source on target"));
        }
        Ok(())
    }
    fn sector_sizes(&self) -> io::Result<(u32, u32)> {
        Ok(self.sectors)
    }
}

fn device() -> Device {
    Device {
        id: "fixture".into(),
        label: "USB A".into(),
        size_bytes: 4096,
        removable: true,
        system: false,
        mounted: false,
        unavailable: None,
    }
}

fn target(file: &File) -> io::Result<Target> {
    Ok(Target {
        device: device(),
        file: file.try_clone()?,
        independent: true,
        #[cfg(windows)]
        writes: Default::default(),
        sectors: (512, 4096),
    })
}

fn image() -> [u8; 1024] {
    let mut bytes = [0; 1024];
    bytes[450] = 0x0c;
    bytes[454] = 1;
    bytes[458] = 1;
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    bytes[512..].fill(7);
    bytes
}

#[test]
fn rejects_links_empty_files_and_disguised_archives() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("disk.img");
    let cancel = AtomicBool::new(false);
    let rejected = || assert!(Source::open(&path, &cancel).is_err());
    fs::write(&path, [])?;
    rejected();
    fs::write(&path, [0; 512])?;
    rejected();
    for index in [0, 450, 458] {
        let mut bytes = image();
        match index {
            0 => bytes[..2].copy_from_slice(&[0x1f, 0x8b]),
            450 => bytes[446..510].fill(0),
            _ => bytes[458] = 2,
        }
        fs::write(&path, bytes)?;
        rejected();
    }
    fs::write(&path, image())?;
    #[cfg(unix)]
    {
        let link = dir.path().join("linked.img");
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(Source::open(&link, &cancel).is_err());
    }
    fs::hard_link(&path, dir.path().join("copy.img"))?;
    rejected();
    Ok(())
}

fn multi_extent_hybrid() -> Vec<u8> {
    let mut bytes = disc::iso(b"wim", false);
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    bytes[450] = 0x17;
    let sectors = (bytes.len() / 512) as u32;
    bytes[458..462].copy_from_slice(&sectors.to_le_bytes());
    disc::add(&mut bytes, 18, b"DATA.BIN;1", 30, 2048, 0x80);
    disc::add(&mut bytes, 18, b"DATA.BIN;1", 32, 2048, 0);
    bytes
}

#[test]
fn accepts_hybrid_with_multi_extent_root_file() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hybrid.iso");
    let bytes = multi_extent_hybrid();
    fs::write(&path, &bytes)?;
    let source = Source::open(&path, &AtomicBool::new(false))?;
    assert_eq!(source.stamp.bytes, bytes.len() as u64);
    assert!(!source.gpt);
    Ok(())
}

#[test]
fn rejects_hybrid_with_wrong_extension_or_invalid_gpt() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hybrid.iso");
    let mut bytes = multi_extent_hybrid();
    let cancel = AtomicBool::new(false);
    let wrong_extension = path.with_extension("bin");
    fs::write(&wrong_extension, &bytes)?;
    let error = Source::open(&wrong_extension, &cancel).err().unwrap();
    assert_eq!(
        error.to_string(),
        "expected a partitioned raw image or a hybrid ISO"
    );

    bytes[450] = 0xee;
    bytes[454] = 1;
    bytes[458] -= 1;
    fs::write(&path, bytes)?;
    let error = Source::open(&path, &cancel).err().unwrap();
    assert_eq!(error.to_string(), "invalid GPT header");
    Ok(())
}

#[test]
fn rejects_hybrid_with_damaged_root() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("damaged.iso");
    let mut bytes = multi_extent_hybrid();
    bytes[18 * 2048] = 1;
    fs::write(&path, bytes)?;
    let error = Source::open(&path, &AtomicBool::new(false)).err().unwrap();
    assert_eq!(error.to_string(), "invalid ISO directory record length");
    Ok(())
}

#[test]
fn hybrid_with_a_truncated_declared_volume_fails_before_selection() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("short.iso");
    let mut bytes = vec![0; 20 * 2048];
    bytes[..512].copy_from_slice(&image()[..512]);
    bytes[446] = 0x80;
    bytes[458] = 79;
    let primary = &mut bytes[16 * 2048..];
    primary[..7].copy_from_slice(b"\x01CD001\x01");
    primary[80..84].copy_from_slice(&100u32.to_le_bytes());
    primary[84..88].copy_from_slice(&100u32.to_be_bytes());
    primary[120..128].copy_from_slice(&[1, 0, 0, 1, 1, 0, 0, 1]);
    primary[128..130].copy_from_slice(&2048u16.to_le_bytes());
    primary[130..132].copy_from_slice(&2048u16.to_be_bytes());
    primary[2048..2055].copy_from_slice(b"\xffCD001\x01");
    fs::write(&path, bytes)?;
    let error = Source::open(&path, &AtomicBool::new(false)).err().unwrap();
    assert!(error.to_string().contains("ISO volume exceeds image size"));
    Ok(())
}

#[test]
fn bad_confirmation_or_changed_source_never_opens_target() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("disk.img");
    fs::write(&path, image())?;
    let cancel = AtomicBool::new(false);
    let refused = |source, disk: Device, size: &str, label: &str| {
        assert!(
            execute(
                source,
                &disk,
                size,
                label,
                &cancel,
                || -> io::Result<Target> { panic!("target was opened") },
                |_| Ok(()),
            )
            .is_err()
        );
    };
    for (size, label) in [("4096", "USB A "), ("04096", "USB A"), ("", "")] {
        refused(Source::open(&path, &cancel)?, device(), size, label);
    }
    for size in [512, 8192] {
        let disk = Device {
            size_bytes: size,
            ..device()
        };
        refused(
            Source::open(&path, &cancel)?,
            disk,
            &size.to_string(),
            "USB A",
        );
    }
    let mounted = Device {
        mounted: true,
        ..device()
    };
    refused(Source::open(&path, &cancel)?, mounted, "4096", "USB A");
    let source = Source::open(&path, &cancel)?;
    cancel.store(true, Ordering::Release);
    refused(source, device(), "4096", "USB A");
    cancel.store(false, Ordering::Release);
    let source = Source::open(&path, &cancel)?;
    #[cfg(unix)]
    {
        fs::rename(&path, dir.path().join("old.img"))?;
        fs::write(&path, image())?;
        refused(source, device(), "4096", "USB A");
        let source = Source::open(&path, &cancel)?;
        let mut modified = image();
        modified[1023] ^= 1;
        fs::write(&path, modified)?;
        refused(source, device(), "4096", "USB A");
    }
    #[cfg(windows)]
    {
        assert!(fs::write(&path, []).is_err());
        assert!(fs::rename(&path, dir.path().join("old.img")).is_err());
        drop(source);
    }
    Ok(())
}

#[test]
fn windows_source_identity_checked_before_writing() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("disk.img");
    fs::write(&path, image())?;
    let cancel = AtomicBool::new(false);
    #[cfg(unix)]
    use std::os::fd::AsRawFd;
    #[cfg(windows)]
    use std::os::windows::io::AsRawHandle;
    #[cfg(unix)]
    let handle = File::as_raw_fd;
    #[cfg(windows)]
    let handle = File::as_raw_handle;

    let original = Some((7, [1; 16]));
    let mut other_id = [1; 16];
    other_id[15] = 2;
    let missing_id = Some((7, [0; 16]));
    let missing_volume = Some((0, [1; 16]));
    for (saved, reopened) in [
        (original, Some((7, other_id))),
        (original, Some((8, [1; 16]))),
        (original, None),
        (None, original),
        (missing_id, missing_id),
        (missing_volume, missing_volume),
        (original, original),
    ] {
        let mut source = Source::open(&path, &cancel)?;
        let retained = handle(&source.file);
        source.identity = Some(Box::new(move |file| {
            let identity = if handle(file) == retained {
                saved
            } else {
                reopened
            };
            let (volume, id) = identity.ok_or(io::ErrorKind::Unsupported)?;
            Ok(FileIdentity { volume, id })
        }));
        let output = tempfile::tempfile()?;
        let result = execute(
            source,
            &device(),
            "4096",
            "USB A",
            &cancel,
            || target(&output),
            |_| Ok(()),
        );
        if saved == original && reopened == original {
            assert_eq!(result?, 1024);
            assert_eq!(output.metadata()?.len(), 4096);
        } else {
            assert!(result.is_err());
            assert_eq!(output.metadata()?.len(), 0);
        }
    }
    Ok(())
}

#[cfg(windows)]
thread_local! {
    pub(super) static IDENTITY_QUERY: std::cell::RefCell<Option<IdentityQuery>> = const { std::cell::RefCell::new(None) };
}

#[cfg(windows)]
#[test]
fn windows_rechecks_reopened_volume_after_target_authorization() -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use std::rc::Rc;

    struct ResetQuery;
    impl Drop for ResetQuery {
        fn drop(&mut self) {
            IDENTITY_QUERY.set(None);
        }
    }

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("disk.img");
    fs::write(&path, image())?;
    let cancel = AtomicBool::new(false);
    for replace in [false, true] {
        let source = Source::open(&path, &cancel)?;
        let retained = source.file.as_raw_handle();
        let opened = Rc::new(Cell::new(false));
        let authorized = Rc::clone(&opened);
        // Override only the native query. Source::check must dispatch to windows_identity.
        IDENTITY_QUERY.set(Some(Box::new(move |file| {
            let changed = replace && authorized.get() && file.as_raw_handle() != retained;
            Ok(FileIdentity {
                volume: if changed { 7 | (1u64 << 63) } else { 7 },
                id: [1; 16],
            })
        })));
        let _reset = ResetQuery;
        let mut output = tempfile::tempfile()?;
        let raw = target(&output)?;
        let writes = raw.writes.clone();
        let result = execute(
            source,
            &device(),
            "4096",
            "USB A",
            &cancel,
            || {
                opened.set(true);
                Ok(raw)
            },
            |_| Ok(()),
        );
        assert!(opened.get());
        if replace {
            let error = result.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput);
            assert_eq!(error.to_string(), "source identity changed or unavailable");
            assert_eq!(writes.load(Ordering::Relaxed), 0);
            assert_eq!(output.metadata()?.len(), 0);
        } else {
            assert_eq!(result?, 1024);
            assert!(writes.load(Ordering::Relaxed) > 0);
            output.rewind()?;
            let mut bytes = Vec::new();
            output.read_to_end(&mut bytes)?;
            let mut expected = image().to_vec();
            expected.resize(4096, 0);
            assert_eq!(bytes, expected);
        }
    }
    Ok(())
}

#[test]
fn checks_opened_target_then_writes_and_verifies() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("disk.img");
    fs::write(&path, image())?;
    let cancel = AtomicBool::new(false);
    let mut output = tempfile::tempfile()?;
    output.write_all(&[0xcc; 4096])?;
    for case in 0..5 {
        let opened = Cell::new(0);
        let mut events = Vec::new();
        let result = execute(
            Source::open(&path, &cancel)?,
            &device(),
            "4096",
            "USB A",
            &cancel,
            || {
                opened.set(opened.get() + 1);
                let mut raw = target(&output)?;
                match case {
                    0 => raw.device.id.push('2'),
                    1 => raw.independent = false,
                    2 => raw.sectors = (4096, 4096),
                    3 => raw.sectors = (512, 512),
                    _ => (),
                }
                Ok(raw)
            },
            |p| {
                events.push((p.phase, p.bytes));
                Ok(())
            },
        );
        assert_eq!(opened.get(), 1);
        output.rewind()?;
        let mut bytes = Vec::new();
        output.read_to_end(&mut bytes)?;
        if case < 4 {
            assert!(result.is_err());
            assert_eq!(bytes, [0xcc; 4096]);
            assert!(events.is_empty());
        } else {
            assert_eq!(result?, 1024);
            assert_eq!(events, [(Phase::Writing, 1024), (Phase::Verifying, 1024)]);
            assert_eq!(&bytes[..1024], &image());
            assert_eq!(&bytes[1024..], &[0; 3072]);
        }
    }
    Ok(())
}

#[test]
fn cancellation_and_display_failure_after_first_write_are_incomplete() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("disk.img");
    fs::write(&path, image())?;
    for phase in [Some(Phase::Writing), Some(Phase::Verifying), None] {
        let output = tempfile::tempfile()?;
        let cancel = AtomicBool::new(false);
        let error = execute(
            Source::open(&path, &cancel)?,
            &device(),
            "4096",
            "USB A",
            &cancel,
            || target(&output),
            |event| {
                if phase.is_none() {
                    return Err(ErrorKind::BrokenPipe.into());
                }
                if phase == Some(event.phase) {
                    cancel.store(true, Ordering::Release);
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("target may be incomplete"));
        assert_eq!(error.kind() == ErrorKind::Interrupted, phase.is_some());
    }
    Ok(())
}
