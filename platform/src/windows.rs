//! Native storage probes and the guarded, one-shot Windows target.
//! A physical-drive number is an address, not an identity or a lease.

#[cfg(windows)]
mod native;
#[cfg(test)]
mod tests;
mod wire;

#[cfg(windows)]
use super::DeviceEnumerator;
use super::RawDevice;
use flintusk_core::{AccessError, Confirmation, Device};
use std::{
    collections::HashSet,
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    sync::atomic::{AtomicBool, Ordering},
};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn denied(message: impl ToString) -> io::Error {
    io::Error::new(ErrorKind::PermissionDenied, message.to_string())
}

fn context(action: &'static str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{action}: {error}"))
}

fn mount_state(
    paths: &[u16],
    length: u32,
    filesystem_mounted: impl FnOnce() -> io::Result<bool>,
) -> io::Result<bool> {
    let paths = paths
        .get(..length as usize)
        .filter(|s| s.last() == Some(&0))
        .ok_or_else(|| invalid("incomplete Windows volume mount information"))?;
    if paths.iter().any(|&c| c != 0) {
        return Ok(true);
    }
    // A mounted filesystem can have neither a drive letter nor a path.
    filesystem_mounted().map_err(|e| context("cannot determine filesystem mount state", e))
}

fn no_proof() -> io::Error {
    io::Error::new(
        ErrorKind::Unsupported,
        "Windows flash disabled: cannot pin the media generation and exclude all disk and \
         partition writers. Use regular-file image output.",
    )
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        Err(io::Error::new(ErrorKind::Interrupted, "cancelled"))
    } else {
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Layout {
    protected: bool,
    identity: [u8; 16],
    partitions: Vec<(u64, u64)>,
}

#[derive(Clone, PartialEq, Eq)]
struct Disk {
    number: u32,
    serial: String,
    label: String,
    generation: Option<u32>,
    usb: bool,
    removable: bool,
    writable: bool,
    capacity: u64,
    logical: u32,
    physical: u32,
    layout: Layout,
}

impl Disk {
    fn id(&self) -> String {
        // Encode the hardware identifier rather than passing device strings to
        // the terminal or interpreting input as a Win32 path.
        use std::fmt::Write;
        let mut id = format!("disk-{}-", self.number);
        for byte in self.serial.bytes() {
            write!(&mut id, "{byte:02x}").expect("formatting into String cannot fail");
        }
        let generation = self
            .generation
            .map_or_else(|| "unknown".into(), |n| n.to_string());
        write!(
            &mut id,
            "-{}-{}-{}-{:032x}",
            generation,
            self.logical,
            self.physical,
            u128::from_le_bytes(self.layout.identity)
        )
        .expect("formatting into String cannot fail");
        id
    }

    fn geometry_valid(&self) -> bool {
        self.logical.is_power_of_two()
            && self.logical >= 512
            && self.physical.is_power_of_two()
            && (self.logical..=65536).contains(&self.physical)
            && self.capacity != 0
            && self.capacity <= i64::MAX as u64
            && self.capacity.is_multiple_of(u64::from(self.physical))
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Volume {
    name: String,
    // Disk number, starting byte and byte count, never a drive letter.
    extents: Vec<(u32, u64, u64)>,
    mounted: bool,
    boot: bool,
    pagefile: bool,
}

#[derive(Clone)]
struct Snapshot {
    disks: Vec<Disk>,
    volumes: Vec<Volume>,
}

impl Snapshot {
    fn discover(
        mut inspect: impl FnMut() -> io::Result<Vec<Disk>>,
        volumes: impl FnOnce() -> io::Result<Vec<Volume>>,
    ) -> io::Result<Self> {
        let disks = inspect()?;
        let volumes = volumes()?;
        if disks != inspect()? {
            return Err(invalid(
                "physical disk identity changed during volume discovery",
            ));
        }
        Ok(Self { disks, volumes })
    }

    fn devices(&self) -> io::Result<Vec<Device>> {
        let mut numbers = HashSet::new();
        for disk in &self.disks {
            if !numbers.insert(disk.number) {
                return Err(invalid("ambiguous physical disk number"));
            }
        }
        let mut names = HashSet::new();
        for volume in &self.volumes {
            if !names.insert(volume.name.to_ascii_lowercase()) {
                return Err(invalid("ambiguous volume identifier"));
            }
            let [(number, offset, length)] = volume.extents.as_slice() else {
                return Err(invalid("missing, multi-disk or fragmented volume extents"));
            };
            let disk = self
                .disks
                .iter()
                .find(|d| d.number == *number)
                .ok_or_else(|| invalid("volume extent refers to an unknown physical disk"))?;
            if *length == 0
                || offset
                    .checked_add(*length)
                    .is_none_or(|end| end > disk.capacity)
            {
                return Err(invalid("volume extent lies outside its disk"));
            }
        }
        let mut devices = Vec::new();
        for disk in &self.disks {
            let mut system = disk.layout.protected;
            let mut mounted = false;
            let mut pagefile = false;
            let mut spans = Vec::new();
            for volume in self.volumes_for(disk.number) {
                system |= volume.boot;
                mounted |= volume.mounted;
                pagefile |= volume.pagefile;
                let (_, start, length) = volume.extents[0];
                spans.push((start, length));
            }
            spans.sort_unstable();
            let inconsistent = !disk.usb
                || !disk.geometry_valid()
                || disk.serial.is_empty()
                || disk.serial.len() > 64
                || self.disks.iter().any(|d| {
                    d.number != disk.number && d.serial.eq_ignore_ascii_case(&disk.serial)
                })
                || spans != disk.layout.partitions
                || spans.windows(2).any(|p| p[0].0 + p[0].1 > p[1].0)
                || spans.iter().any(|(start, length)| {
                    !start.is_multiple_of(disk.logical.into())
                        || !length.is_multiple_of(disk.logical.into())
                });
            devices.push(Device {
                id: disk.id(),
                label: disk.label.clone(),
                size_bytes: disk.capacity,
                removable: disk.removable,
                system,
                mounted,
                unavailable: if pagefile {
                    Some(AccessError::InUse)
                } else if !disk.writable {
                    Some(AccessError::ReadOnly)
                } else if inconsistent {
                    Some(AccessError::Inconsistent)
                } else {
                    None
                },
            });
        }
        Ok(devices)
    }

    fn volumes_for(&self, number: u32) -> impl Iterator<Item = &Volume> {
        self.volumes
            .iter()
            .filter(move |v| v.extents[0].0 == number)
    }

    fn select(self, id: &str) -> io::Result<WindowsTarget> {
        let devices = self.devices()?;
        let index = devices
            .iter()
            .position(|d| d.id == id)
            .ok_or_else(|| invalid("selected Windows disk disappeared or changed"))?;
        let device = &devices[index];
        let disk = &self.disks[index];
        if !disk.usb {
            return Err(denied("not a known USB transport"));
        }
        if device.system {
            return Err(denied(
                "system, boot, recovery or reserved partition on disk",
            ));
        }
        if device.unavailable == Some(AccessError::InUse) {
            return Err(denied("volume contains an active pagefile"));
        }
        if device.unavailable == Some(AccessError::Inconsistent) {
            return Err(denied(
                "ambiguous hardware identity, geometry or partition mapping",
            ));
        }
        // Run the shared identity/duplicate/refusal policy before prompting too.
        Confirmation::new(&devices, id, &disk.capacity.to_string(), &disk.label).map_err(denied)?;
        let mut volumes: Vec<_> = self.volumes_for(disk.number).cloned().collect();
        volumes.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(WindowsTarget {
            devices,
            index,
            disk: disk.clone(),
            volumes,
        })
    }
}

#[cfg(windows)]
pub struct WindowsDevices;

#[cfg(windows)]
impl DeviceEnumerator for WindowsDevices {
    fn enumerate(&self) -> io::Result<Vec<Device>> {
        native::Windows.snapshot()?.devices()
    }
}

#[cfg(windows)]
impl WindowsDevices {
    pub fn select_usb(&self, id: &str) -> io::Result<WindowsTarget> {
        native::Windows.snapshot()?.select(id)
    }
}

pub struct WindowsTarget {
    devices: Vec<Device>,
    index: usize,
    disk: Disk,
    volumes: Vec<Volume>,
}

trait Backend: Send {
    type Lease: Send;
    type Lock: Send;
    type Handle: Read + Write + Seek + Send;

    fn snapshot(&self) -> io::Result<Snapshot>;
    /// Must pin this media generation and its topology and exclude competing
    /// writers (including existing raw handles) until the lease is dropped.
    fn protect(&self, disk: &Disk, volumes: &[Volume]) -> io::Result<Self::Lease>;
    fn lock(&self, volume: &Volume) -> io::Result<Self::Lock>;
    fn open(&self, number: u32) -> io::Result<Self::Handle>;
    fn inspect(&self, handle: &Self::Handle, number: u32) -> io::Result<Disk>;
    fn source_disk(&self, source: &std::fs::File) -> io::Result<u32>;
    fn sync(&self, handle: &Self::Handle) -> io::Result<()>;
}

impl WindowsTarget {
    pub fn device(&self) -> &Device {
        &self.devices[self.index]
    }

    #[cfg(windows)]
    pub fn open_cancellable(
        self,
        size_bytes: &str,
        label: &str,
        cancel: &AtomicBool,
    ) -> io::Result<impl RawDevice + use<>> {
        self.acquire(native::Windows, size_bytes, label, cancel)
    }

    fn acquire<B: Backend>(
        self,
        backend: B,
        size: &str,
        label: &str,
        cancel: &AtomicBool,
    ) -> io::Result<Guard<B>> {
        check_cancel(cancel)?;
        let device = self.device();
        let confirmed =
            Confirmation::new(&self.devices, &device.id, size, label).map_err(denied)?;
        let fresh = backend.snapshot()?.select(&device.id)?;
        confirmed.recheck(&fresh.devices).map_err(denied)?;
        if self.disk != fresh.disk || self.volumes != fresh.volumes || device != fresh.device() {
            return Err(invalid(
                "Windows disk or volume mapping changed; select again",
            ));
        }
        check_cancel(cancel)?;
        if self.disk.generation.is_none() {
            return Err(no_proof());
        }
        let lease = backend.protect(&self.disk, &self.volumes)?;
        let mut locks = Locks(Vec::new());
        for volume in &self.volumes {
            check_cancel(cancel)?;
            locks.0.push(backend.lock(volume)?);
        }
        check_cancel(cancel)?;
        let handle = backend.open(self.disk.number)?;
        if backend.inspect(&handle, self.disk.number)? != self.disk {
            return Err(invalid("opened disk identity or geometry changed"));
        }
        check_cancel(cancel)?;
        Ok(Guard {
            handle,
            _locks: locks,
            _lease: lease,
            backend,
            number: self.disk.number,
            device: device.clone(),
            sectors: (self.disk.logical, self.disk.physical),
            offset: 0,
        })
    }
}

struct Locks<T>(Vec<T>);

impl<T> Drop for Locks<T> {
    fn drop(&mut self) {
        while self.0.pop().is_some() {}
    }
}

// Fields drop in declaration order: close the physical disk first, then
// release volume locks, and only then give up the media/exclusion lease.
struct Guard<B: Backend> {
    handle: B::Handle,
    _locks: Locks<B::Lock>,
    _lease: B::Lease,
    backend: B,
    number: u32,
    device: Device,
    sectors: (u32, u32),
    offset: u64,
}

impl<B: Backend> Guard<B> {
    fn check_io(&self, bytes: &[u8]) -> io::Result<()> {
        let alignment = self.sectors.1 as usize;
        if !bytes.is_empty()
            && (!bytes.len().is_multiple_of(alignment)
                || bytes.as_ptr().align_offset(alignment) != 0
                || bytes.len() > u32::MAX as usize
                || bytes.len() as u64 > self.device.size_bytes - self.offset)
        {
            return Err(invalid("unaligned or out-of-range Windows raw I/O"));
        }
        Ok(())
    }

    fn advance(&mut self, n: usize, requested: usize) -> io::Result<usize> {
        if n > requested || !n.is_multiple_of(self.sectors.1 as usize) {
            self.offset = self.device.size_bytes;
            return Err(invalid("invalid Windows raw I/O count"));
        }
        self.offset += n as u64;
        Ok(n)
    }
}

impl<B: Backend> Read for Guard<B> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.check_io(bytes)?;
        let n = self.handle.read(bytes)?;
        self.advance(n, bytes.len())
    }
}

impl<B: Backend> Write for Guard<B> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.check_io(bytes)?;
        let n = self.handle.write(bytes)?;
        self.advance(n, bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

impl<B: Backend> Seek for Guard<B> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let end = self.device.size_bytes;
        let offset = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.offset.checked_add_signed(n),
            SeekFrom::End(n) => end.checked_add_signed(n),
        }
        .filter(|n| *n <= end && n.is_multiple_of(self.sectors.1.into()))
        .ok_or_else(|| invalid("unaligned or out-of-range Windows raw seek"))?;
        if self.handle.seek(SeekFrom::Start(offset))? != offset {
            return Err(invalid("unexpected raw disk position"));
        }
        self.offset = offset;
        Ok(offset)
    }
}

impl<B: Backend> RawDevice for Guard<B> {
    fn device(&self) -> &Device {
        &self.device
    }

    fn sector_sizes(&self) -> io::Result<(u32, u32)> {
        Ok(self.sectors)
    }

    fn check_source(&self, source: &std::fs::File) -> io::Result<()> {
        if self.backend.source_disk(source)? == self.number {
            return Err(denied("source is on the selected Windows disk"));
        }
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        self.backend.sync(&self.handle)
    }
}
