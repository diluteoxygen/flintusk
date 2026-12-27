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

    #[test]
    fn partition_requires_unique_number_and_selected_parent() {
        let selected = super::super::tests::target();
        let status = sysfs::Status {
            partitions: vec!["sdb1".into()],
            numbers: vec![2064, 2065],
            ..Default::default()
        };
        let check = |objects: &ManagedObjects| {
            membership(objects, &selected.identity, &status, selected.device())
        };
        let mut objects = ManagedObjects::new();
        let disk = ObjectPath::try_from("/block").unwrap();
        let child = ObjectPath::try_from("/child").unwrap();
        let drive = ObjectPath::try_from("/drive").unwrap();
        for (path, number, size, name) in [
            (disk.clone(), 2064u64, 4096u64, "sdb"),
            (child.clone(), 2065u64, 3584u64, "sdb1"),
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
        assert!(check(&objects).is_err());
        objects.get_mut(&child).unwrap().insert(
            PARTITION.try_into().unwrap(),
            Properties::from([
                ("Table".into(), disk.into()),
                ("Offset".into(), 512u64.into()),
                ("Size".into(), 3584u64.into()),
            ]),
        );
        assert_eq!(check(&objects).unwrap(), selected.topology.partitions);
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
