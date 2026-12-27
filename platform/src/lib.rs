use std::io::{Read, Result, Seek, Write};

use flintusk_core::Device;

pub trait DeviceEnumerator {
    fn enumerate(&self) -> Result<Vec<Device>>;
}

pub trait RawDevice: Read + Write + Seek + Send {
    fn device(&self) -> &Device;
    fn sync_all(&self) -> Result<()>;
}

pub trait Formatter {
    fn format_fat32(&self, target: &mut dyn RawDevice, label: &str) -> Result<()>;
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{LinuxDevices, UsbTarget};
