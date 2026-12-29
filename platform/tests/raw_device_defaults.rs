use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};

use flintusk_core::Device;
use flintusk_platform::RawDevice;

struct Target(Device);

impl Target {
    fn new() -> Self {
        Self(Device {
            id: "target".into(),
            label: "USB".into(),
            size_bytes: 4096,
            system: false,
            mounted: false,
            unavailable: None,
            removable: true,
        })
    }
}

impl Read for Target {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        panic!("unexpected target read")
    }
}

impl Write for Target {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        panic!("unexpected target write")
    }

    fn flush(&mut self) -> io::Result<()> {
        panic!("unexpected target flush")
    }
}

impl Seek for Target {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        panic!("unexpected target seek")
    }
}

impl RawDevice for Target {
    fn device(&self) -> &Device {
        &self.0
    }

    fn sync_all(&self) -> io::Result<()> {
        panic!("unexpected target sync")
    }
}

#[test]
fn default_sector_sizes_rejects_unknown_geometry() {
    let error = Target::new().sector_sizes().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
}

#[test]
fn default_check_source_rejects_unproven_independence() {
    let source = tempfile::tempfile().unwrap();
    let error = Target::new().check_source(&source).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
}
