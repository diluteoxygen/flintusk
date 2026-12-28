use super::{
    BLOCK, DRIVE, LinuxDevices, PARTITION, block_name, collect, invalid, property, snapshot, sysfs,
};
use crate::{Device, RawDevice};
use evidence::{Exclusion, LinuxExclusion, Topology};
use flintusk_core::Confirmation;
use linux_raw_sys::ioctl::{BLKGETDISKSEQ, BLKGETSIZE64, BLKPBSZGET, BLKSSZGET};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use zbus::{
    blocking::Connection,
    fdo::ManagedObjects,
    zvariant::{ObjectPath, Value},
};

mod evidence;
#[cfg(test)]
mod regression;

#[derive(Debug, PartialEq)]
struct Identity {
    block: String,
    drive: String,
    number: u64,
    sequence: u64,
}

/// A USB disk observed before asking the user for its capacity and label.
pub struct UsbTarget {
    devices: Vec<Device>,
    index: usize,
    identity: Identity,
    topology: Topology,
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "USB target changed or inconsistent",
    )
}

fn denied(reason: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

fn sequence(path: &Path) -> io::Result<u64> {
    let text = fs::read_to_string(path.join("diskseq"))?;
    let digits = text.trim_end();
    digits
        .parse::<u64>()
        .ok()
        .filter(|n| *n != 0 && n.to_string() == digits)
        .ok_or_else(changed)
}

fn identify(objects: &ManagedObjects, name: &str, sequence: u64) -> io::Result<Identity> {
    if sequence == 0 {
        return Err(changed());
    }
    let mut result = None;
    for (path, interfaces) in objects {
        let Some(block) = interfaces.get(BLOCK) else {
            continue;
        };
        if block_name(block)? != name {
            continue;
        }
        if result.is_some() || interfaces.contains_key(PARTITION) {
            return Err(changed());
        }
        let drive: &ObjectPath = property(block, "Drive")?;
        let properties = objects
            .get(drive)
            .and_then(|o| o.get(DRIVE))
            .ok_or_else(|| invalid("Drive"))?;
        if property::<&str>(properties, "ConnectionBus")? != "usb" {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "target is not a USB disk",
            ));
        }
        result = Some(Identity {
            block: path.to_string(),
            drive: drive.to_string(),
            number: property(block, "DeviceNumber")?,
            sequence,
        });
    }
    result.ok_or_else(changed)
}

impl LinuxDevices {
    /// Desktop rows survive refreshes; bind them to a generation without
    /// changing the path-shaped IDs used by the existing CLI list command.
    pub fn review_devices(&self) -> io::Result<Vec<Device>> {
        let mut devices = crate::DeviceEnumerator::enumerate(self)?;
        for device in &mut devices {
            if device.refusal().is_none() {
                let name = device.id.strip_prefix("/dev/").ok_or_else(changed)?;
                let generation = sequence(&Path::new("/sys/class/block").join(name))?;
                device.id.push_str(&format!("@{generation}"));
            }
        }
        Ok(devices)
    }

    pub fn select_usb(&self, id: &str) -> io::Result<UsbTarget> {
        Self::select_with(id, Path::new("/sys"), Path::new("/proc"), || {
            snapshot().map_err(io::Error::other)
        })
    }

    fn select_with(
        id: &str,
        sys: &Path,
        proc: &Path,
        snapshot: impl FnOnce() -> io::Result<ManagedObjects>,
    ) -> io::Result<UsbTarget> {
        let (base, generation) = match id.split_once('@') {
            Some((base, value)) => (base, Some(value)),
            None => (id, None),
        };
        let name = base
            .strip_prefix("/dev/")
            .filter(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
            .ok_or_else(|| invalid("Device"))?;
        let path = sys.join("class/block").join(name);
        // Bracket enumeration so a reused kernel name cannot cross the prompt.
        let before = sequence(&path)?;
        if generation.is_some_and(|value| value != before.to_string()) {
            return Err(changed());
        }
        let objects = snapshot()?;
        let mut selected = None;
        let mut devices = collect(&objects, |node| {
            let status = sysfs::inspect(sys, proc, node)?;
            if node == name {
                selected = Some(status.clone());
            }
            Ok(status)
        })?;
        let index = devices
            .iter()
            .position(|d| d.id == base)
            .ok_or_else(changed)?;
        if let Some(reason) = devices[index].refusal() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                reason.to_string(),
            ));
        }
        let identity = identify(&objects, name, before)?;
        let topology = Topology::read(
            &objects,
            &identity,
            &selected.ok_or_else(changed)?,
            &path,
            &devices[index],
        )?;
        if sequence(&path)? != before {
            return Err(changed());
        }
        // Topology matches the kernel path. Only the selection carries a generation.
        devices[index].id = id.to_owned();
        let device = &devices[index];
        Confirmation::new(&devices, id, &device.size_bytes.to_string(), &device.label)
            .map_err(denied)?;
        Ok(UsbTarget {
            devices,
            index,
            identity,
            topology,
        })
    }
}

impl UsbTarget {
    pub fn device(&self) -> &Device {
        &self.devices[self.index]
    }

    /// Logical and physical sector sizes in bytes, respectively.
    pub fn sector_sizes(&self) -> (u32, u32) {
        (self.topology.logical, self.topology.physical)
    }

    pub fn open(self, size_bytes: &str, label: &str) -> io::Result<impl RawDevice + use<>> {
        self.open_cancellable(size_bytes, label, &AtomicBool::new(false))
    }

    pub fn open_cancellable(
        self,
        size_bytes: &str,
        label: &str,
        cancel: &AtomicBool,
    ) -> io::Result<impl RawDevice + use<>> {
        self.acquire(
            size_bytes,
            label,
            cancel,
            |id| LinuxDevices.select_usb(id),
            &LinuxExclusion,
            udisks_open,
        )
    }

    fn revalidate(&self, fresh: &Self) -> io::Result<()> {
        if fresh.identity != self.identity
            || fresh.topology != self.topology
            || fresh.device() != self.device()
        {
            return Err(changed());
        }
        Ok(())
    }

    fn acquire<F: Descriptor, E: Exclusion<F>>(
        self,
        size_bytes: &str,
        label: &str,
        cancel: &AtomicBool,
        mut refresh: impl FnMut(&str) -> io::Result<Self>,
        exclusion: &E,
        transport: impl FnOnce(OpenRequest<'_>) -> io::Result<F>,
    ) -> io::Result<UsbDisk<F, E::Guard>> {
        let check_cancel = || {
            if cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "flash cancelled",
                ));
            }
            Ok(())
        };
        check_cancel()?;
        let device = self.device();
        let confirmed =
            Confirmation::new(&self.devices, &device.id, size_bytes, label).map_err(denied)?;
        let before = refresh(&device.id)?;
        self.revalidate(&before)?;
        confirmed.recheck(&before.devices).map_err(denied)?;
        check_cancel()?;
        exclusion.probe(&before)?.require_idle()?;
        check_cancel()?;
        let file = transport(open_exclusive(&self.identity))?;
        check_cancel()?;
        self.validate_descriptor(&file)?;
        // Authorization may have blocked indefinitely. Atomically check and
        // exclude other writers before taking the final snapshot.
        let guard = exclusion.claim(&self, &file)?;
        let disk = UsbDisk {
            file,
            _guard: guard,
            device: device.clone(),
            sequence: self.identity.sequence,
            alignment: u64::from(self.topology.physical),
        };
        check_cancel()?;
        let after = refresh(&device.id)?;
        self.revalidate(&after)?;
        Confirmation::new(&after.devices, &device.id, size_bytes, label).map_err(denied)?;
        self.validate_descriptor(&disk.file)?;
        check_cancel()?;
        Ok(disk)
    }

    fn validate_descriptor(&self, file: &impl Descriptor) -> io::Result<()> {
        let info = file.describe()?;
        if !info.block
            || info.mode & libc::O_ACCMODE != libc::O_RDWR
            || info.mode & libc::O_APPEND != 0
            || info.flags & libc::FD_CLOEXEC == 0
            || info.sectors != self.sector_sizes()
        {
            return Err(changed());
        }
        self.identity
            .check_handle(self.device(), info.number, info.size, file.generation()?)
    }
}

struct UsbDisk<F, G> {
    // Rust drops fields in declaration order: close the fd before releasing exclusion.
    file: F,
    _guard: G,
    device: Device,
    sequence: u64,
    alignment: u64,
}

struct OpenRequest<'a> {
    destination: &'static str,
    path: &'a str,
    interface: &'static str,
    method: &'static str,
    mode: &'static str,
    options: HashMap<&'static str, Value<'static>>,
}

fn open_exclusive(identity: &Identity) -> OpenRequest<'_> {
    OpenRequest {
        destination: "org.freedesktop.UDisks2",
        path: &identity.block,
        interface: BLOCK,
        method: "OpenDevice",
        mode: "rw",
        options: HashMap::from([("flags", Value::I32(libc::O_EXCL | libc::O_CLOEXEC))]),
    }
}

fn udisks_open(request: OpenRequest<'_>) -> io::Result<File> {
    let bus = Connection::system().map_err(io::Error::other)?;
    let reply = bus
        .call_method(
            Some(request.destination),
            request.path,
            Some(request.interface),
            request.method,
            &(request.mode, request.options),
        )
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("UDisks2 OpenDevice failed; no fallback attempted: {e}"),
            )
        })?;
    decode_open_reply(reply)
}

fn decode_open_reply(reply: zbus::Message) -> io::Result<File> {
    let body = reply.body();
    if reply.message_type() != zbus::message::Type::MethodReturn
        || body.signature() != &zbus::zvariant::Signature::Fd
        || body.len() != size_of::<u32>()
        || body.data().fds().len() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a single descriptor from UDisks2 OpenDevice",
        ));
    }
    let fd: zbus::zvariant::OwnedFd = body.deserialize().map_err(io::Error::other)?;
    Ok(File::from(OwnedFd::from(fd)))
}

struct Metadata {
    block: bool,
    number: u64,
    mode: i32,
    flags: i32,
    size: u64,
    sectors: (u32, u32),
}

trait Descriptor: Read + Write + Seek + Send {
    fn describe(&self) -> io::Result<Metadata>;
    fn generation(&self) -> io::Result<u64>;
    fn source_generation(&self, source: &File) -> io::Result<u64>;
    fn sync(&self) -> io::Result<()>;
}

impl Descriptor for File {
    fn describe(&self) -> io::Result<Metadata> {
        let meta = self.metadata()?;
        if !meta.file_type().is_block_device() {
            return Err(changed());
        }
        // SAFETY: both queries only read flags from this live descriptor.
        let mode = unsafe { libc::fcntl(self.as_raw_fd(), libc::F_GETFL) };
        if mode < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: F_GETFD takes no additional arguments.
        let flags = unsafe { libc::fcntl(self.as_raw_fd(), libc::F_GETFD) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Metadata {
            block: true,
            number: meta.rdev(),
            mode,
            flags,
            size: block_value(self, BLKGETSIZE64)?,
            sectors: (
                sector_size(self, BLKSSZGET)?,
                sector_size(self, BLKPBSZGET)?,
            ),
        })
    }

    fn generation(&self) -> io::Result<u64> {
        block_value(self, BLKGETDISKSEQ)
    }

    fn source_generation(&self, source: &File) -> io::Result<u64> {
        let dev = source.metadata()?.dev();
        let path = fs::canonicalize(format!(
            "/sys/dev/block/{}:{}",
            libc::major(dev),
            libc::minor(dev)
        ))?;
        let parent = if path.join("partition").try_exists()? {
            path.parent().ok_or_else(changed)?
        } else {
            path.as_path()
        };
        // Do not guess the leaf device(s) of virtual or composite filesystems.
        if !parent.starts_with("/sys/devices")
            || parent.starts_with("/sys/devices/virtual")
            || fs::read_dir(parent.join("slaves"))?
                .next()
                .transpose()?
                .is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "source must be on a directly mapped disk",
            ));
        }
        sequence(parent)
    }

    fn sync(&self) -> io::Result<()> {
        self.sync_all()
    }
}

impl Identity {
    fn check_handle(
        &self,
        device: &Device,
        number: u64,
        size: u64,
        sequence: u64,
    ) -> io::Result<()> {
        if number != self.number || size != device.size_bytes || sequence != self.sequence {
            return Err(changed());
        }
        Ok(())
    }
}

fn block_value(file: &File, request: u32) -> io::Result<u64> {
    assert!(matches!(request, BLKGETDISKSEQ | BLKGETSIZE64));
    let mut value = 0_u64;
    // SAFETY: both permitted block ioctls fill one u64 through this live pointer.
    if unsafe { libc::ioctl(file.as_raw_fd(), request as _, &mut value) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

fn sector_size(file: &File, request: u32) -> io::Result<u32> {
    assert!(matches!(request, BLKSSZGET | BLKPBSZGET));
    let mut value = 0u32;
    // SAFETY: these two ioctls write one 32-bit block size to this live pointer.
    if unsafe { libc::ioctl(file.as_raw_fd(), request as _, &mut value) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

impl<F: Descriptor, G> UsbDisk<F, G> {
    fn check_media(&self) -> io::Result<()> {
        if self.file.generation()? != self.sequence {
            return Err(changed());
        }
        Ok(())
    }
}

impl<F: Descriptor, G: Send> RawDevice for UsbDisk<F, G> {
    fn device(&self) -> &Device {
        &self.device
    }
    fn sector_sizes(&self) -> io::Result<(u32, u32)> {
        self.check_media()?;
        Ok(self.file.describe()?.sectors)
    }
    fn check_source(&self, source: &File) -> io::Result<()> {
        self.check_media()?;
        if self.file.source_generation(source)? == self.sequence {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "source is on the selected USB disk",
            ));
        }
        self.check_media()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.check_media()?;
        self.file.sync()?;
        self.check_media()
    }
}

impl<F: Descriptor, G> Write for UsbDisk<F, G> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.check_media()?;
        let offset = self.file.stream_position()?;
        let length = buf.len() as u64;
        if !offset.is_multiple_of(self.alignment)
            || !length.is_multiple_of(self.alignment)
            || offset
                .checked_add(length)
                .is_none_or(|end| end > self.device.size_bytes)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unaligned or out-of-bounds USB write",
            ));
        }
        let written = self.file.write(buf)?;
        self.check_media()?;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.check_media()?;
        self.file.flush()
    }
}

impl<F: Descriptor, G> Read for UsbDisk<F, G> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check_media()?;
        let read = self.file.read(buf)?;
        self.check_media()?;
        Ok(read)
    }
}

impl<F: Descriptor, G> Seek for UsbDisk<F, G> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.check_media()?;
        self.file.seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::regression::World;
    use super::*;
    use crate::linux::Properties;
    use zbus::zvariant::{OwnedValue, Str};

    pub(super) fn target() -> UsbTarget {
        UsbTarget {
            devices: vec![Device {
                id: "/dev/sdb".into(),
                label: "Rescue".into(),
                size_bytes: 4096,
                system: false,
                mounted: false,
                unavailable: None,
                removable: true,
            }],
            index: 0,
            identity: Identity {
                block: "/block".into(),
                drive: "/drive".into(),
                number: 2064,
                sequence: 42,
            },
            topology: Topology {
                logical: 512,
                physical: 4096,
                partitions: vec![evidence::Partition {
                    name: "sdb1".into(),
                    block: "/child".into(),
                    number: 2065,
                    offset: 512,
                    size: 3584,
                }],
            },
        }
    }

    #[test]
    fn requires_a_usb_drive_and_whole_disk() {
        let mut objects = ManagedObjects::new();
        let block = ObjectPath::try_from("/block").unwrap();
        let drive = ObjectPath::try_from("/drive").unwrap();
        objects.entry(block.clone().into()).or_default().insert(
            BLOCK.try_into().unwrap(),
            Properties::from([
                (
                    "Device".into(),
                    OwnedValue::try_from(Value::from(b"/dev/sdb\0".to_vec())).unwrap(),
                ),
                ("Drive".into(), drive.clone().into()),
                ("DeviceNumber".into(), 2064u64.into()),
            ]),
        );
        objects
            .entry(drive.clone().into())
            .or_default()
            .insert(DRIVE.try_into().unwrap(), Properties::new());
        assert!(identify(&objects, "sdb", 42).is_err());
        for bus in ["ata", "usb"] {
            objects
                .get_mut(&drive)
                .unwrap()
                .get_mut(DRIVE)
                .unwrap()
                .insert("ConnectionBus".into(), Str::from(bus).into());
            let result = identify(&objects, "sdb", 42);
            if bus == "usb" {
                assert_eq!(result.unwrap(), target().identity);
                assert!(identify(&objects, "sdb", 0).is_err());
            } else {
                assert!(result.is_err());
            }
        }
        objects
            .get_mut(&block)
            .unwrap()
            .insert(PARTITION.try_into().unwrap(), Properties::new());
        assert!(identify(&objects, "sdb", 42).is_err());
    }

    #[test]
    fn confirmation_precedes_any_open_request() {
        for (size, label) in [("4095", "Rescue"), ("4096", "rescue")] {
            let result = target().acquire(
                size,
                label,
                &AtomicBool::new(false),
                |_| panic!("refreshed"),
                &LinuxExclusion,
                |_| -> io::Result<File> { panic!("opened") },
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn refuses_changes_before_and_during_authorization() {
        let changes: [fn(&mut UsbTarget); 13] = [
            |t| t.identity.sequence += 1,
            |t| t.identity.sequence = 0,
            |t| t.identity.number += 1,
            |t| t.identity.drive.push('2'),
            |t| t.identity.block.push('2'),
            |t| t.topology.partitions.clear(),
            |t| t.topology.partitions[0].number += 1,
            |t| t.topology.partitions[0].offset = 0,
            |t| t.topology.logical = 4096,
            |t| t.devices[0].label.push('!'),
            |t| t.devices[0].mounted = true,
            |t| t.devices[0].size_bytes += 512,
            |t| t.devices.push(t.devices[0].clone()),
        ];
        for change in changes {
            for phase in 1..=2 {
                let mut refreshes = 0;
                let world = World::default();
                let result = target().acquire(
                    "4096",
                    "Rescue",
                    &AtomicBool::new(false),
                    |_| {
                        refreshes += 1;
                        let mut fresh = target();
                        if refreshes == phase {
                            change(&mut fresh);
                        }
                        Ok(fresh)
                    },
                    &world,
                    |request| world.open(request),
                );
                assert!(result.is_err());
                let opens = usize::from(phase == 2);
                world.assert_closed(opens, opens, 0);
                assert_eq!(refreshes, phase);
            }
        }
    }

    #[test]
    fn requires_exact_descriptor_identity() {
        let selected = target();
        for (number, bytes, sequence) in [(2065, 4096, 42), (2064, 8192, 42), (2064, 4096, 43)] {
            assert!(
                selected
                    .identity
                    .check_handle(selected.device(), number, bytes, sequence)
                    .is_err()
            );
        }
        selected
            .identity
            .check_handle(selected.device(), 2064, 4096, 42)
            .unwrap();
    }
}
