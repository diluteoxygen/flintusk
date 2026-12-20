#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("direct I/O benchmark requires Linux");
}

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    linux::run()
}

#[cfg(target_os = "linux")]
mod linux {
    use std::cell::Cell;
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use flintusk_core::Device;
    use flintusk_platform::RawDevice;
    use flintusk_writer::{Options, write_image};
    use tempfile::{Builder, NamedTempFile, tempfile_in};

    const BLOCK: usize = 4 << 20;
    const SIZE: u64 = 256 << 20;
    const ALIGN: usize = 4096;

    struct Target {
        file: NamedTempFile,
        device: Device,
        synced: Cell<Option<Instant>>,
    }

    impl Read for Target {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.file.read(buf)
        }
    }

    impl Write for Target {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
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
            self.file.as_file().sync_all()?;
            self.synced.set(Some(Instant::now()));
            Ok(())
        }
    }

    fn direct_file(dir: &Path) -> io::Result<NamedTempFile> {
        Builder::new().make_in(dir, |path| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_DIRECT)
                .open(path)
        })
    }

    fn rate(elapsed: Duration) -> f64 {
        (SIZE >> 20) as f64 / elapsed.as_secs_f64()
    }

    fn baseline(
        dir: &Path,
        source: &mut File,
        buf: &mut [u8],
        hash: blake3::Hash,
    ) -> io::Result<()> {
        let mut dest = direct_file(dir)?;
        source.rewind()?;
        let mut dd = Command::new("dd");
        dd.args(["bs=4M", "oflag=direct", "conv=fsync", "status=none"])
            .stdin(source.try_clone()?)
            .stdout(dest.as_file().try_clone()?);
        let start = Instant::now();
        if !dd.status()?.success() {
            return Err(io::Error::other("dd failed"));
        }
        let write = start.elapsed();
        dest.rewind()?;
        let start = Instant::now();
        let mut actual = blake3::Hasher::new();
        for _ in 0..SIZE / BLOCK as u64 {
            dest.read_exact(buf)?;
            actual.update(buf);
        }
        assert_eq!(actual.finalize(), hash);
        println!(
            "dd {:.1} MiB/s, sequential verify {:.1} MiB/s",
            rate(write),
            rate(start.elapsed())
        );
        Ok(())
    }

    pub fn run() -> io::Result<()> {
        let dir = std::env::args_os()
            .nth(1)
            .ok_or_else(|| io::Error::other("expected a directory"))?;
        let dir = Path::new(&dir);
        let mut source = tempfile_in(dir)?;
        let mut storage = vec![0u8; BLOCK + ALIGN];
        let offset = storage.as_ptr().align_offset(ALIGN);
        let buf = &mut storage[offset..offset + BLOCK];
        let mut stream = blake3::Hasher::new().finalize_xof();
        let mut expected = blake3::Hasher::new();
        for _ in 0..SIZE / BLOCK as u64 {
            stream.fill(buf);
            expected.update(buf);
            source.write_all(buf)?;
        }
        source.sync_all()?;
        baseline(dir, &mut source, buf, expected.finalize())?;

        for queue_depth in [1, 2, 4] {
            let mut target = Target {
                file: direct_file(dir)?,
                device: Device {
                    id: "file".into(),
                    label: "benchmark".into(),
                    size_bytes: SIZE,
                    system: false,
                    mounted: false,
                    removable: true,
                    unavailable: None,
                },
                synced: Cell::new(None),
            };
            let options = Options {
                queue_depth,
                alignment: ALIGN,
                expected_bytes: Some(SIZE),
            };
            source.rewind()?;
            let start = Instant::now();
            let bytes = write_image(
                &mut source,
                &mut target,
                options,
                &AtomicBool::new(false),
                |_| {},
            )?;
            let end = Instant::now();
            assert_eq!(bytes, SIZE);
            let synced = target.synced.get().expect("missing sync");
            println!(
                "depth {queue_depth} write {:.1} MiB/s, verify {:.1} MiB/s",
                rate(synced - start),
                rate(end - synced)
            );
        }
        Ok(())
    }
}
