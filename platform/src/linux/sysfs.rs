use std::{fs, io, path::Path};

#[derive(Default)]
pub(super) struct Status {
    pub(super) removable: bool,
    pub(super) mounted: bool,
    pub(super) system: bool,
    pub(super) in_use: bool,
    pub(super) partitions: Vec<String>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Linux block device metadata",
    )
}

fn device_number(value: &str) -> io::Result<(u32, u32)> {
    let (major, minor) = value.split_once(':').ok_or_else(invalid)?;
    Ok((
        major.parse().map_err(|_| invalid())?,
        minor.parse().map_err(|_| invalid())?,
    ))
}

pub(super) fn inspect(sys: &Path, proc: &Path, name: &str) -> io::Result<Status> {
    if name.contains('/') || matches!(name, "" | "." | "..") {
        return Err(invalid());
    }
    let disk = sys.join("class/block").join(name);
    if disk.join("partition").try_exists()? {
        return Err(invalid());
    }
    let removable = match fs::read_to_string(disk.join("removable"))?.trim() {
        "1" => true,
        "0" => false,
        _ => return Err(invalid()),
    };
    let mut status = Status {
        removable,
        ..Status::default()
    };
    for entry in fs::read_dir(&disk)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.path().join("partition").try_exists()? {
            status
                .partitions
                .push(entry.file_name().into_string().map_err(|_| invalid())?);
        }
    }
    status.partitions.sort_unstable();
    let mut numbers = Vec::new();
    let mut nodes = vec![format!("/dev/{name}")];
    nodes.extend(status.partitions.iter().map(|part| format!("/dev/{part}")));
    for path in
        std::iter::once(disk.clone()).chain(status.partitions.iter().map(|part| disk.join(part)))
    {
        let dev = fs::read_to_string(path.join("dev"))?;
        numbers.push(device_number(dev.trim())?);
        status.in_use |= fs::read_dir(path.join("holders"))?
            .next()
            .transpose()?
            .is_some();
    }

    let mounts = fs::read_to_string(proc.join("self/mountinfo"))?;
    if mounts.is_empty() {
        return Err(invalid());
    }
    for line in mounts.lines() {
        let mut fields = line.split_ascii_whitespace();
        let number = device_number(fields.nth(2).ok_or_else(invalid)?)?;
        let target = fields.nth(1).ok_or_else(invalid)?;
        // Btrfs can report an anonymous device number for a mounted subvolume.
        let source = fields
            .skip_while(|field| *field != "-")
            .nth(2)
            .ok_or_else(invalid)?;
        if numbers.contains(&number) || nodes.iter().any(|node| node == source) {
            status.mounted = true;
            status.system |= matches!(target, "/" | "/boot" | "/boot/efi" | "/efi");
        }
    }

    let swaps = fs::read_to_string(proc.join("swaps"))?;
    let mut lines = swaps.lines();
    if lines
        .next()
        .and_then(|line| line.split_ascii_whitespace().next())
        != Some("Filename")
    {
        return Err(invalid());
    }
    for line in lines {
        let source = line.split_ascii_whitespace().next().ok_or_else(invalid)?;
        status.in_use |= nodes.iter().any(|node| node == source);
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_disk_and_partition_users() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("flintusk-sysfs-{}", std::process::id()));
        fs::create_dir(&root)?;
        let disk = root.join("class/block/sdb");
        let part = disk.join("sdb1");
        fs::create_dir_all(disk.join("holders"))?;
        fs::create_dir_all(part.join("holders"))?;
        fs::write(disk.join("removable"), "1\n")?;
        fs::write(disk.join("dev"), "8:16\n")?;
        fs::write(part.join("dev"), "8:17\n")?;
        fs::write(part.join("partition"), "1\n")?;
        fs::create_dir(root.join("self"))?;
        let mounts = root.join("self/mountinfo");
        let swaps = root.join("swaps");
        fs::write(&swaps, "Filename Type Size Used Priority\n")?;
        let read = || inspect(&root, &root, "sdb");
        assert!(read().is_err());
        fs::write(&mounts, "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n")?;
        let status = read()?;
        assert_eq!(status.partitions, ["sdb1"]);
        assert!(status.removable && !status.system && !status.mounted && !status.in_use);

        fs::write(disk.join("partition"), "1")?;
        assert!(read().is_err());
        fs::remove_file(disk.join("partition"))?;

        fs::write(&mounts, "2 1 8:16 / /media/disk rw - vfat /dev/sdb rw\n")?;
        let status = read()?;
        assert!(status.mounted && !status.system);
        for path in ["/", "/boot", "/boot/efi"] {
            fs::write(
                &mounts,
                format!("2 1 8:17 / {path} rw - ext4 /dev/sdb1 rw\n"),
            )?;
            let status = read()?;
            assert!(status.mounted && status.system);
        }
        fs::write(&mounts, "2 1 0:42 / /efi rw - btrfs /dev/sdb1 rw\n")?;
        let status = read()?;
        assert!(status.mounted && status.system);
        fs::write(&mounts, "2 1 0:42 / /media/data rw - btrfs /dev/sdb1 rw\n")?;
        let status = read()?;
        assert!(status.mounted && !status.system);
        fs::write(&mounts, "2 1 0:42 / /efi rw - btrfs /dev/sdc1 rw\n")?;
        let status = read()?;
        assert!(!status.mounted && !status.system);

        fs::write(
            &swaps,
            "Filename Type Size Used Priority\n/dev/sdb1 partition 8 0 -2\n",
        )?;
        assert!(read()?.in_use);
        fs::write(&swaps, "Filename Type Size Used Priority\n")?;
        fs::write(part.join("holders/dm-0"), "")?;
        assert!(read()?.in_use);
        fs::write(part.join("dev"), "invalid")?;
        assert!(read().is_err());
        fs::remove_dir_all(root)
    }
}
