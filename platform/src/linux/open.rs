use super::{
    BLOCK, DRIVE, LinuxDevices, PARTITION, block_name, collect, invalid, property, snapshot, sysfs,
};
use crate::{Device, RawDevice};
use flintusk_core::Confirmation;
use linux_raw_sys::ioctl::{BLKGETDISKSEQ, BLKGETSIZE64};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::Path,
};
use zbus::{
    blocking::Connection,
    fdo::ManagedObjects,
    zvariant::{ObjectPath, Value},
};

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
    pub fn select_usb(&self, id: &str) -> io::Result<UsbTarget> {
        let name = id
            .strip_prefix("/dev/")
            .filter(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
            .ok_or_else(|| invalid("Device"))?;
        let path = Path::new("/sys/class/block").join(name);
        // Bracket enumeration so a reused kernel name cannot cross the prompt.
        let before = sequence(&path)?;
        let objects = snapshot().map_err(io::Error::other)?;
        let devices = collect(&objects, |node| {
            sysfs::inspect(Path::new("/sys"), Path::new("/proc"), node)
        })?;
        let index = devices
            .iter()
            .position(|d| d.id == id)
            .ok_or_else(changed)?;
        if let Some(reason) = devices[index].refusal() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                reason.to_string(),
            ));
        }
        let identity = identify(&objects, name, before)?;
        let dev = fs::read_to_string(path.join("dev"))?;
        let number = identity.number;
        if number == 0
            || dev.trim_end() != format!("{}:{}", libc::major(number), libc::minor(number))
            || sequence(&path)? != before
        {
            return Err(changed());
        }
        Ok(UsbTarget {
            devices,
            index,
            identity,
        })
    }
}

impl UsbTarget {
    pub fn device(&self) -> &Device {
        &self.devices[self.index]
    }

    pub fn open(self, size_bytes: &str, label: &str) -> io::Result<impl RawDevice + use<>> {
        self.acquire(
            size_bytes,
            label,
            |id| LinuxDevices.select_usb(id),
            open_exclusive,
        )
    }

    fn acquire<T>(
        self,
        size_bytes: &str,
        label: &str,
        mut refresh: impl FnMut(&str) -> io::Result<Self>,
        open: impl FnOnce(&Identity, &Device) -> io::Result<T>,
    ) -> io::Result<T> {
        let device = self.device();
        let confirmed =
            Confirmation::new(&self.devices, &device.id, size_bytes, label).map_err(denied)?;
        let before = refresh(&device.id)?;
        if before.identity != self.identity || before.device() != device {
            return Err(changed());
        }
        confirmed.recheck(&before.devices).map_err(denied)?;
        let handle = open(&self.identity, device)?;
        // A polkit prompt may have kept OpenDevice pending for an arbitrary time.
        let after = refresh(&device.id)?;
        if after.identity != self.identity || after.device() != device {
            return Err(changed());
        }
        Confirmation::new(&after.devices, &device.id, size_bytes, label).map_err(denied)?;
        Ok(handle)
    }
}

struct UsbDisk {
    device: Device,
    file: File,
    sequence: u64,
}

fn open_exclusive(identity: &Identity, device: &Device) -> io::Result<UsbDisk> {
    let flags = libc::O_EXCL | libc::O_CLOEXEC;
    let options = HashMap::from([("flags", Value::I32(flags))]);
    let bus = Connection::system().map_err(io::Error::other)?;
    let reply = bus
        .call_method(
            Some("org.freedesktop.UDisks2"),
            identity.block.as_str(),
            Some(BLOCK),
            "OpenDevice",
            &("rw", options),
        )
        .map_err(io::Error::other)?;
    let fd: zbus::zvariant::OwnedFd = reply.body().deserialize().map_err(io::Error::other)?;
    let file = File::from(OwnedFd::from(fd));
    let metadata = file.metadata()?;
    if !metadata.file_type().is_block_device() {
        return Err(changed());
    }
    // SAFETY: F_GETFL only reads the status flags of this live descriptor.
    let mode = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if mode < 0 {
        return Err(io::Error::last_os_error());
    }
    if mode & libc::O_ACCMODE != libc::O_RDWR || mode & libc::O_APPEND != 0 {
        return Err(changed());
    }
    identity.check_handle(
        device,
        metadata.rdev(),
        block_value(&file, BLKGETSIZE64)?,
        block_value(&file, BLKGETDISKSEQ)?,
    )?;
    Ok(UsbDisk {
        device: device.clone(),
        file,
        sequence: identity.sequence,
    })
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

impl UsbDisk {
    fn check_media(&self) -> io::Result<()> {
        if block_value(&self.file, BLKGETDISKSEQ)? != self.sequence {
            return Err(changed());
        }
        Ok(())
    }
}

impl RawDevice for UsbDisk {
    fn device(&self) -> &Device {
        &self.device
    }
    fn sync_all(&self) -> io::Result<()> {
        self.check_media()?;
        self.file.sync_all()
    }
}

impl Write for UsbDisk {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.check_media()?;
        self.file.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.check_media()?;
        self.file.flush()
    }
}

impl Read for UsbDisk {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check_media()?;
        self.file.read(buf)
    }
}

impl Seek for UsbDisk {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::Properties;
    use zbus::zvariant::{OwnedValue, Str};

    fn target() -> UsbTarget {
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
                |_| panic!("refreshed"),
                |_, _| -> io::Result<()> { panic!("opened") },
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn refuses_changes_before_and_during_authorization() {
        let changes: [fn(&mut UsbTarget); 6] = [
            |t| t.identity.sequence += 1,
            |t| t.identity.number += 1,
            |t| t.identity.drive.push('2'),
            |t| t.devices[0].mounted = true,
            |t| t.devices[0].size_bytes += 512,
            |t| t.devices.push(t.devices[0].clone()),
        ];
        for change in changes {
            for phase in 1..=2 {
                let mut refreshes = 0;
                let mut opened = false;
                let result = target().acquire(
                    "4096",
                    "Rescue",
                    |_| {
                        refreshes += 1;
                        let mut fresh = target();
                        if refreshes == phase {
                            change(&mut fresh);
                        }
                        Ok(fresh)
                    },
                    |_, _| {
                        opened = true;
                        Ok(())
                    },
                );
                assert!(result.is_err());
                assert_eq!(opened, phase == 2);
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
            .acquire(
                "4096",
                "Rescue",
                |_| Ok(target()),
                |identity, device| identity.check_handle(device, 2064, 4096, 42),
            )
            .unwrap();
    }
}
