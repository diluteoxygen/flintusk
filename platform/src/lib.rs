use std::io::{Read, Result, Seek, Write};

use flintusk_core::Device;

pub trait DeviceEnumerator {
    fn enumerate(&self) -> Result<Vec<Device>>;
}

pub trait RawDevice: Read + Write + Seek + Send {
    fn device(&self) -> &Device;
    fn sync_all(&self) -> Result<()>;

    /// Logical and physical sector sizes for a guarded destructive transfer.
    fn sector_sizes(&self) -> Result<(u32, u32)> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "target sector sizes are unknown",
        ))
    }

    fn check_source(&self, _source: &std::fs::File) -> Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "cannot prove source storage is independent of the target",
        ))
    }
}

pub trait Formatter {
    fn format_fat32(&self, target: &mut dyn RawDevice, label: &str) -> Result<()>;
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{LinuxDevices, UsbTarget};

#[cfg(target_os = "linux")]
pub use linux::{LinuxDevices as HostDevices, UsbTarget as HostTarget};
#[cfg(target_os = "linux")]
pub const WRITE_BLOCKER: Option<&str> = Some(
    "Linux flash disabled: UDisks2 cannot exclude existing raw writers on the disk and its partitions. Use regular-file image output.",
);

#[cfg(any(windows, test))]
mod windows;
#[cfg(windows)]
pub use windows::{WindowsDevices, WindowsDevices as HostDevices, WindowsTarget as HostTarget};
#[cfg(windows)]
pub const WRITE_BLOCKER: Option<&str> = Some(
    "Windows flash disabled: media generation and exclusive access are not proven. Use regular-file image output.",
);

// Exercise the production pipeline against private guarded fakes without
// exposing an authorization bypass or adding a writer -> platform -> writer cycle.
#[cfg(test)]
extern crate self as flintusk_platform;
#[cfg(test)]
#[path = "../../writer/src/pipeline.rs"]
pub mod fixture_pipeline;

#[cfg(test)]
fn verify_fixture(target: &mut dyn RawDevice) -> Result<()> {
    use fixture_pipeline::{Options, Phase, write_checked};
    use std::sync::atomic::AtomicBool;

    #[repr(align(4096))]
    struct Block([u8; 4096]);

    target.check_source(&tempfile::tempfile()?)?;
    assert_eq!(target.sector_sizes()?, (512, 4096));
    let mut expected = Block([0; 4096]);
    expected.0[..1024].fill(0x5a);
    let mut events = Vec::new();
    let bytes = write_checked(
        &expected.0[..1024],
        target,
        Options {
            expected_bytes: Some(1024),
            queue_depth: 1,
            alignment: 4096,
        },
        &AtomicBool::new(false),
        |p| events.push((p.phase, p.bytes, p.total)),
        blake3::hash(&expected.0),
    )?;
    assert_eq!(bytes, 1024);
    assert_eq!(
        events,
        [
            (Phase::Writing, 1024, Some(1024)),
            (Phase::Verifying, 1024, Some(1024)),
        ]
    );
    let mut actual = Block([0xff; 4096]);
    target.rewind()?;
    target.read_exact(&mut actual.0)?;
    assert_eq!(actual.0, expected.0);
    Ok(())
}
