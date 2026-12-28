use super::*;
use std::collections::HashSet;

#[derive(Debug, PartialEq)]
pub(super) struct Partition {
    pub name: String,
    pub block: String,
    pub number: u64,
    pub offset: u64,
    pub size: u64,
}

#[derive(Debug, PartialEq)]
pub(super) struct Topology {
    pub partitions: Vec<Partition>,
    pub logical: u32,
    pub physical: u32,
}

impl Topology {
    pub fn read(
        objects: &ManagedObjects,
        identity: &Identity,
        status: &sysfs::Status,
        disk: &Path,
        device: &Device,
    ) -> io::Result<Self> {
        let sectors = |path: &Path| -> io::Result<u64> {
            fs::read_to_string(path)?
                .trim_end()
                .parse::<u64>()
                .ok()
                .and_then(|v| v.checked_mul(512))
                .ok_or_else(changed)
        };
        let queue = |name: &str| -> io::Result<u32> {
            fs::read_to_string(disk.join("queue").join(name))?
                .trim_end()
                .parse()
                .map_err(|_| changed())
        };
        let logical = queue("logical_block_size")?;
        let physical = queue("physical_block_size")?;
        if logical < 512
            || !logical.is_power_of_two()
            || physical < logical
            || !physical.is_power_of_two()
            || !device.size_bytes.is_multiple_of(u64::from(physical))
            || sectors(&disk.join("size"))? != device.size_bytes
        {
            return Err(changed());
        }
        let partitions = membership(objects, identity, status, device)?;
        for part in &partitions {
            let path = disk.join(&part.name);
            if sectors(&path.join("start"))? != part.offset
                || sectors(&path.join("size"))? != part.size
                || !part.offset.is_multiple_of(u64::from(logical))
                || !part.size.is_multiple_of(u64::from(logical))
            {
                return Err(changed());
            }
        }
        Ok(Self {
            partitions,
            logical,
            physical,
        })
    }
}

fn membership(
    objects: &ManagedObjects,
    identity: &Identity,
    status: &sysfs::Status,
    device: &Device,
) -> io::Result<Vec<Partition>> {
    if status.numbers.len() != status.partitions.len() + 1
        || status.numbers[0] != identity.number
        || identity.number == 0
        || identity.sequence == 0
    {
        return Err(changed());
    }
    let mut seen = HashSet::new();
    let mut partitions = Vec::new();
    for (path, interfaces) in objects {
        let Some(props) = interfaces.get(BLOCK) else {
            continue;
        };
        let number = property::<u64>(props, "DeviceNumber")?;
        let drive = property::<&ObjectPath>(props, "Drive")?;
        let partition = interfaces.get(PARTITION);
        let parent = partition
            .map(|part| property::<&ObjectPath>(part, "Table"))
            .transpose()?;
        if !status.numbers.contains(&number)
            && drive.as_str() != identity.drive
            && parent.is_none_or(|table| table.as_str() != identity.block)
        {
            continue;
        }
        if drive.as_str() != identity.drive || !seen.insert(number) {
            return Err(changed());
        }
        if number == identity.number {
            // A model fallback is useful for listing, but is not a disk label.
            let label = property::<&str>(props, "IdLabel")?;
            if label.trim().is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "cannot confirm a USB disk without a label",
                ));
            }
            if path.as_str() != identity.block
                || partition.is_some()
                || label != device.label
                || property::<u64>(props, "Size")? != device.size_bytes
                || device.id != format!("/dev/{}", block_name(props)?)
            {
                return Err(changed());
            }
            continue;
        }
        let part = partition.ok_or_else(changed)?;
        let name = block_name(props)?;
        let index = status
            .partitions
            .iter()
            .position(|n| *n == name)
            .ok_or_else(changed)?;
        let offset = property::<u64>(part, "Offset")?;
        let size = property::<u64>(part, "Size")?;
        if status.numbers[index + 1] != number
            || parent.ok_or_else(changed)?.as_str() != identity.block
            || size == 0
            || size != property::<u64>(props, "Size")?
            || offset
                .checked_add(size)
                .is_none_or(|end| end > device.size_bytes)
        {
            return Err(changed());
        }
        partitions.push(Partition {
            name,
            block: path.to_string(),
            number,
            offset,
            size,
        });
    }
    if seen.len() != status.numbers.len() {
        return Err(changed());
    }
    partitions.sort_unstable_by_key(|part| part.number);
    Ok(partitions)
}

// An idle probe alone never authorizes I/O. The provider must also be able
// to atomically exclude *all* other writers at claim time.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) enum Access {
    Idle,
    Busy,
    Unknown,
}

impl Access {
    pub fn require_idle(self) -> io::Result<()> {
        match self {
            Self::Idle => Ok(()),
            Self::Busy => Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "another writer has the USB disk or a partition open",
            )),
            Self::Unknown => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Linux flash disabled: UDisks2 cannot exclude ordinary raw writers on the disk \
                 and all partitions; use file output until kernel-enforced exclusion is available",
            )),
        }
    }
}

pub(super) trait Exclusion<F> {
    type Guard: Send;

    fn probe(&self, target: &UsbTarget) -> io::Result<Access>;

    // Must account for already-open descriptors and deny new conflicting
    // opens, including aliases and new children, until Guard is dropped.
    fn claim(&self, target: &UsbTarget, own: &F) -> io::Result<Self::Guard>;
}

pub(super) struct LinuxExclusion;

impl<F> Exclusion<F> for LinuxExclusion {
    type Guard = std::convert::Infallible;

    fn probe(&self, _: &UsbTarget) -> io::Result<Access> {
        // O_EXCL excludes other *claims*, not ordinary nonexclusive opens.
        // Neither /proc scans nor advisory locks can establish this guarantee.
        Ok(Access::Unknown)
    }

    fn claim(&self, _: &UsbTarget, _: &F) -> io::Result<Self::Guard> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::Properties;
    use zbus::zvariant::{OwnedValue, Str};

    fn status() -> sysfs::Status {
        sysfs::Status {
            partitions: vec!["sdb1".into()],
            numbers: vec![2064, 2065],
            ..Default::default()
        }
    }

    fn blocks(disk_size: u64, child_size: u64) -> ManagedObjects {
        let mut objects = ManagedObjects::new();
        let disk = ObjectPath::try_from("/block").unwrap();
        let child = ObjectPath::try_from("/child").unwrap();
        let drive = ObjectPath::try_from("/drive").unwrap();
        for (path, number, size, name) in [
            (disk.clone(), 2064u64, disk_size, "sdb"),
            (child.clone(), 2065u64, child_size, "sdb1"),
        ] {
            let bytes = format!("/dev/{name}\0").into_bytes();
            objects.entry(path.into()).or_default().insert(
                BLOCK.try_into().unwrap(),
                Properties::from([
                    ("DeviceNumber".into(), number.into()),
                    ("Drive".into(), drive.clone().into()),
                    ("IdLabel".into(), Str::from("Rescue").into()),
                    ("Size".into(), size.into()),
                    (
                        "Device".into(),
                        OwnedValue::try_from(Value::from(bytes)).unwrap(),
                    ),
                ]),
            );
        }
        objects
    }

    fn add_partition(objects: &mut ManagedObjects, offset: u64, size: u64) {
        let disk = ObjectPath::try_from("/block").unwrap();
        let child = ObjectPath::try_from("/child").unwrap();
        objects.get_mut(&child).unwrap().insert(
            PARTITION.try_into().unwrap(),
            Properties::from([
                ("Table".into(), disk.into()),
                ("Offset".into(), offset.into()),
                ("Size".into(), size.into()),
            ]),
        );
    }

    fn read_topology(logical: u32, offset: u64, size: u64) -> io::Result<Topology> {
        let mut selected = super::super::tests::target();
        selected.devices[0].size_bytes = 8192;
        let root = tempfile::tempdir()?;
        let disk = root.path();
        fs::create_dir(disk.join("queue"))?;
        fs::create_dir(disk.join("sdb1"))?;
        fs::write(disk.join("size"), "16")?;
        fs::write(disk.join("queue/physical_block_size"), "4096")?;
        fs::write(disk.join("queue/logical_block_size"), logical.to_string())?;
        fs::write(disk.join("sdb1/start"), (offset / 512).to_string())?;
        fs::write(disk.join("sdb1/size"), (size / 512).to_string())?;
        let mut objects = blocks(8192, size);
        add_partition(&mut objects, offset, size);
        Topology::read(
            &objects,
            &selected.identity,
            &status(),
            disk,
            selected.device(),
        )
    }

    #[test]
    fn topology_accepts_logically_aligned_partitions() -> io::Result<()> {
        for (logical, offset, size) in [(512, 512, 3584), (4096, 4096, 4096)] {
            let topology = read_topology(logical, offset, size)?;
            assert_eq!(topology.logical, logical);
            assert_eq!(topology.partitions[0].offset, offset);
            assert_eq!(topology.partitions[0].size, size);
        }
        Ok(())
    }

    #[test]
    fn topology_rejects_misaligned_partition_offset() {
        let err = read_topology(4096, 512, 4096).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn topology_rejects_misaligned_partition_length() {
        let err = read_topology(4096, 4096, 512).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn partition_requires_unique_number_and_selected_parent() {
        let selected = super::super::tests::target();
        let status = status();
        let check = |objects: &ManagedObjects| {
            membership(objects, &selected.identity, &status, selected.device())
        };
        let mut objects = blocks(4096, 3584);
        assert!(check(&objects).is_err());
        add_partition(&mut objects, 512, 3584);
        assert_eq!(check(&objects).unwrap(), selected.topology.partitions);
        let child = ObjectPath::try_from("/child").unwrap();
        let drive = ObjectPath::try_from("/drive").unwrap();
        let duplicate = objects.get(&child).unwrap().clone();
        let alias = ObjectPath::try_from("/alias").unwrap();
        objects.insert(alias.clone().into(), duplicate);
        assert!(check(&objects).is_err());
        objects.remove(&alias);
        objects
            .get_mut(&child)
            .unwrap()
            .get_mut(PARTITION)
            .unwrap()
            .insert("Table".into(), drive.into());
        assert!(check(&objects).is_err());
    }
}
