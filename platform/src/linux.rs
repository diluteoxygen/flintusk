mod open;
pub use open::UsbTarget;
mod sysfs;
use flintusk_core::AccessError;
#[cfg(test)]
mod tests;

use std::{collections::HashMap, io, path::Path};
use zbus::{
    blocking::{Connection, fdo::ObjectManagerProxy},
    fdo::ManagedObjects,
    zvariant::{Array, ObjectPath, OwnedValue},
};

use super::{Device, DeviceEnumerator};

const BLOCK: &str = "org.freedesktop.UDisks2.Block";
const DRIVE: &str = "org.freedesktop.UDisks2.Drive";
const PARTITION: &str = "org.freedesktop.UDisks2.Partition";
const SWAP: &str = "org.freedesktop.UDisks2.Swapspace";
const FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
type Properties = HashMap<String, OwnedValue>;

pub struct LinuxDevices;

fn snapshot() -> zbus::Result<ManagedObjects> {
    let bus = Connection::system()?;
    let manager = ObjectManagerProxy::builder(&bus)
        .destination("org.freedesktop.UDisks2")?
        .path("/org/freedesktop/UDisks2")?
        .build()?;
    Ok(manager.get_managed_objects()?)
}

impl DeviceEnumerator for LinuxDevices {
    fn enumerate(&self) -> io::Result<Vec<Device>> {
        let objects = snapshot().map_err(|e| io::Error::other(format!("UDisks2: {e}")))?;
        collect_for_listing(&objects, |name| {
            sysfs::inspect(Path::new("/sys"), Path::new("/proc"), name)
        })
    }
}

fn invalid(key: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("missing or invalid UDisks2 {key}"),
    )
}

fn property<'a, T: TryFrom<&'a OwnedValue>>(props: &'a Properties, key: &str) -> io::Result<T> {
    props
        .get(key)
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| invalid(key))
}

fn block_name(block: &Properties) -> io::Result<String> {
    let raw = block.get("Device").ok_or_else(|| invalid("Device"))?;
    let bytes = Vec::<u8>::try_from(raw.clone()).map_err(|_| invalid("Device"))?;
    let name = std::ffi::CStr::from_bytes_with_nul(&bytes)
        .ok()
        .and_then(|s| s.to_str().ok())
        .and_then(|s| s.strip_prefix("/dev/"))
        .filter(|name| !name.is_empty() && !name.contains('/') && !matches!(*name, "." | ".."))
        .ok_or_else(|| invalid("Device"))?;
    Ok(name.to_owned())
}

fn collect_for_listing(
    objects: &ManagedObjects,
    inspect: impl FnMut(&str) -> io::Result<sysfs::Status>,
) -> io::Result<Vec<Device>> {
    collect_devices(objects, inspect, LabelPolicy::Listing)
}

fn collect(
    objects: &ManagedObjects,
    inspect: impl FnMut(&str) -> io::Result<sysfs::Status>,
) -> io::Result<Vec<Device>> {
    collect_devices(objects, inspect, LabelPolicy::Acquisition)
}

enum LabelPolicy {
    Listing,
    Acquisition,
}

fn collect_devices(
    objects: &ManagedObjects,
    mut inspect: impl FnMut(&str) -> io::Result<sysfs::Status>,
    labels: LabelPolicy,
) -> io::Result<Vec<Device>> {
    let mut blocks = HashMap::new();
    for interfaces in objects.values() {
        let Some(block) = interfaces.get(BLOCK) else {
            continue;
        };
        let drive: &ObjectPath = property(block, "Drive")?;
        if drive.as_str() == "/" {
            continue;
        }
        let name = block_name(block)?;
        if blocks.insert(name, (block, interfaces, drive)).is_some() {
            return Err(invalid("Device"));
        }
    }

    let mut devices = Vec::new();
    for (name, &(block, interfaces, path)) in &blocks {
        if interfaces.contains_key(PARTITION) {
            continue;
        }
        let drive = objects
            .get(path)
            .and_then(|o| o.get(DRIVE))
            .ok_or_else(|| invalid("Drive"))?;
        let mut status = inspect(name)?;
        let mut unavailable = status.in_use.then_some(AccessError::InUse);
        let mut membership_matches = true;
        for (other, (_, interfaces, parent)) in &blocks {
            if *parent == path
                && interfaces.contains_key(PARTITION)
                && !status.partitions.contains(other)
            {
                membership_matches = false;
                unavailable = Some(AccessError::Inconsistent);
            }
        }
        for node in std::iter::once(name).chain(&status.partitions) {
            let Some(&(props, ifaces, parent)) = blocks.get(node) else {
                membership_matches = false;
                unavailable = Some(AccessError::Inconsistent);
                continue;
            };
            status.system |= property::<bool>(props, "HintSystem")?;
            if parent != path || ifaces.contains_key(PARTITION) != (node != name) {
                membership_matches = false;
                unavailable = Some(AccessError::Inconsistent);
            } else if property::<bool>(props, "ReadOnly")? {
                unavailable = Some(AccessError::ReadOnly);
            } else if property::<bool>(props, "HintIgnore")? {
                unavailable = Some(AccessError::Ignored);
            }
            if let Some(swap) = ifaces.get(SWAP)
                && property::<bool>(swap, "Active")?
            {
                unavailable = Some(AccessError::InUse);
            }
            if let Some(fs) = ifaces.get(FILESYSTEM) {
                status.mounted |= !property::<&Array>(fs, "MountPoints")?.is_empty();
            }
        }
        let label: &str = property(block, "IdLabel")?;
        let model: &str = property(drive, "Model")?;
        let label = match labels {
            LabelPolicy::Acquisition if label.is_empty() => model.trim(),
            LabelPolicy::Listing if label.trim().is_empty() && !membership_matches => model.trim(),
            LabelPolicy::Listing if label.trim().is_empty() => {
                let mut candidates = status
                    .partitions
                    .iter()
                    .filter_map(|node| blocks.get(node))
                    .map(|(props, _, _)| property::<&str>(props, "IdLabel"))
                    .filter(|label| !matches!(label, Ok(value) if value.trim().is_empty()));
                match (candidates.next(), candidates.next()) {
                    (Some(Ok(sole)), None) => sole,
                    _ => model.trim(),
                }
            }
            _ => label,
        };
        devices.push(Device {
            id: format!("/dev/{name}"),
            label: label.to_owned(),
            size_bytes: property(block, "Size")?,
            system: status.system,
            mounted: status.mounted,
            unavailable,
            removable: status.removable && property::<bool>(drive, "Removable")?,
        });
    }
    devices.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(devices)
}
