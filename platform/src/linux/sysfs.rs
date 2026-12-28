use std::{
    collections::HashSet,
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
};

#[derive(Clone, Default)]
pub(super) struct Status {
    pub(super) removable: bool,
    pub(super) mounted: bool,
    pub(super) system: bool,
    pub(super) in_use: bool,
    pub(super) partitions: Vec<String>,
    // Whole disk first, then one dev_t per sorted partition.
    pub(super) numbers: Vec<u64>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Linux block device metadata",
    )
}

fn device_number(value: &str) -> io::Result<u64> {
    let (major, minor) = value.split_once(':').ok_or_else(invalid)?;
    let major = major.parse().map_err(|_| invalid())?;
    let minor = minor.parse().map_err(|_| invalid())?;
    if value != format!("{major}:{minor}") {
        return Err(invalid());
    }
    Ok(libc::makedev(major, minor))
}

pub(super) fn inspect(sys: &Path, proc: &Path, name: &str) -> io::Result<Status> {
    inspect_with(sys, proc, name, |source, swap_file| {
        let metadata = fs::metadata(source)?;
        if swap_file && metadata.is_file() {
            return Ok(metadata.dev());
        }
        if !metadata.file_type().is_block_device() {
            return Err(invalid());
        }
        Ok(metadata.rdev())
    })
}

fn inspect_with(
    sys: &Path,
    proc: &Path,
    name: &str,
    resolve: impl Fn(&str, bool) -> io::Result<u64>,
) -> io::Result<Status> {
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
    let mut indices = HashSet::new();
    for entry in fs::read_dir(&disk)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if entry.path().join("partition").try_exists()? {
            let index = fs::read_to_string(entry.path().join("partition"))?;
            let value = index.trim_end();
            let index = value.parse::<u32>().map_err(|_| invalid())?;
            if index == 0 || value != index.to_string() || !indices.insert(index) {
                return Err(invalid());
            }
            status
                .partitions
                .push(entry.file_name().into_string().map_err(|_| invalid())?);
        } else if entry.path().join("dev").try_exists()? {
            return Err(invalid());
        }
    }
    status.partitions.sort_unstable();
    let mut nodes = vec![format!("/dev/{name}")];
    nodes.extend(status.partitions.iter().map(|part| format!("/dev/{part}")));
    for path in
        std::iter::once(disk.clone()).chain(status.partitions.iter().map(|part| disk.join(part)))
    {
        let dev = fs::read_to_string(path.join("dev"))?;
        let number = device_number(dev.trim_end())?;
        if number == 0 || status.numbers.contains(&number) {
            return Err(invalid());
        }
        status.numbers.push(number);
        status.in_use |= fs::read_dir(path.join("holders"))?
            .next()
            .transpose()?
            .is_some();
    }

    let matches_node = |source: &str| -> io::Result<bool> {
        if nodes.iter().any(|node| node == source) {
            return Ok(true);
        }
        Ok(status.numbers.contains(&resolve(source, false)?))
    };
    let mounts = fs::read_to_string(proc.join("self/mountinfo"))?;
    if mounts.is_empty() {
        return Err(invalid());
    }
    for line in mounts.lines() {
        let mut fields = line.split_ascii_whitespace();
        let number = device_number(fields.nth(2).ok_or_else(invalid)?)?;
        let target = fields.nth(1).ok_or_else(invalid)?;
        fields
            .next()
            .filter(|field| *field != "-")
            .ok_or_else(invalid)?;
        fields.find(|field| *field == "-").ok_or_else(invalid)?;
        let filesystem = fields.next().ok_or_else(invalid)?;
        let source = fields.next().ok_or_else(invalid)?;
        fields.next().ok_or_else(invalid)?;
        // Btrfs can report an anonymous device number for a mounted subvolume.
        let anonymous_block = libc::major(number) == 0
            && (source.starts_with('/') || matches!(filesystem, "btrfs" | "bcachefs"));
        if status.numbers.contains(&number)
            || nodes.iter().any(|node| node == source)
            || (anonymous_block && matches_node(source)?)
        {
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
        let mut fields = line.split_ascii_whitespace();
        let source = fields.next().ok_or_else(invalid)?;
        match fields.next() {
            Some("partition") => status.in_use |= matches_node(source)?,
            Some("file") => status.in_use |= status.numbers.contains(&resolve(source, true)?),
            _ => return Err(invalid()),
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_missing_mount_options() -> io::Result<()> {
        check_truncated_mount("2 1 8:16 / /media/disk - vfat /dev/sdb rw\n")
    }

    #[test]
    fn reject_missing_superblock_options() -> io::Result<()> {
        check_truncated_mount("2 1 8:17 / /media/data rw shared:1 - ext4 /dev/sdb1\n")
    }

    fn check_truncated_mount(record: &str) -> io::Result<()> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        let disk = root.join("class/block/sdb");
        fs::create_dir_all(disk.join("holders"))?;
        fs::write(disk.join("removable"), "1\n")?;
        fs::write(disk.join("dev"), "8:16\n")?;
        fs::create_dir(root.join("self"))?;
        fs::write(root.join("self/mountinfo"), record)?;
        fs::write(root.join("swaps"), "Filename Type Size Used Priority\n")?;
        let result = inspect_with(root, root, "sdb", |_, _| Err(invalid()));
        assert_eq!(
            result.err().map(|err| err.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        Ok(())
    }

    #[test]
    fn partition_indices_must_be_canonical_and_unique() -> io::Result<()> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        let disk = root.join("class/block/sdb");
        fs::create_dir_all(disk.join("holders"))?;
        fs::write(disk.join("removable"), "1\n")?;
        fs::write(disk.join("dev"), "8:16\n")?;
        for (name, dev) in [("sdb2", "8:18"), ("sdb1", "8:17")] {
            let part = disk.join(name);
            fs::create_dir_all(part.join("holders"))?;
            fs::write(part.join("dev"), dev)?;
        }
        fs::create_dir(root.join("self"))?;
        fs::write(
            root.join("self/mountinfo"),
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n",
        )?;
        fs::write(root.join("swaps"), "Filename Type Size Used Priority\n")?;
        let read = || inspect_with(root, root, "sdb", |_, _| Err(invalid()));
        fs::write(disk.join("sdb2/partition"), "2\n")?;
        for index in ["+1\n", "01\n"] {
            fs::write(disk.join("sdb1/partition"), index)?;
            assert!(
                matches!(read(), Err(error) if error.kind() == io::ErrorKind::InvalidData),
                "accepted partition index {index:?}"
            );
        }

        fs::write(disk.join("sdb1/partition"), "1\n")?;
        fs::write(disk.join("sdb2/partition"), "1\n")?;
        assert!(matches!(read(), Err(error) if error.kind() == io::ErrorKind::InvalidData));

        fs::write(disk.join("sdb2/partition"), "2\n")?;
        let status = read()?;
        assert_eq!(status.partitions, ["sdb1", "sdb2"]);
        assert_eq!(
            status.numbers,
            [
                libc::makedev(8, 16),
                libc::makedev(8, 17),
                libc::makedev(8, 18)
            ]
        );
        Ok(())
    }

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
        let read = || {
            inspect_with(&root, &root, "sdb", |source, _| match source {
                "/dev/sdc1" => Ok(2081),
                "/dev/disk/by-id/child" | "/run/aliases/child" => Ok(2065),
                _ => Err(io::ErrorKind::PermissionDenied.into()),
            })
        };
        assert!(read().is_err());
        fs::write(&mounts, "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n")?;
        let status = read()?;
        assert_eq!(status.partitions, ["sdb1"]);
        assert!(status.removable && !status.system && !status.mounted && !status.in_use);

        fs::write(disk.join("partition"), "1")?;
        assert!(read().is_err());
        fs::remove_file(disk.join("partition"))?;

        fs::write(
            &mounts,
            "2 1 8:16 / /media/disk rw shared:1 master:2 - vfat /dev/sdb rw\n",
        )?;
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
            &mounts,
            "2 1 0:42 / /efi rw - btrfs /dev/disk/by-id/child rw\n",
        )?;
        assert!(read()?.system);
        fs::write(
            &mounts,
            "2 1 0:42 / /efi rw - btrfs /run/aliases/child rw\n",
        )?;
        assert!(read()?.system);
        fs::write(&mounts, "2 1 0:42 / /efi rw - btrfs /run/missing rw\n")?;
        assert_eq!(
            read().err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::write(&mounts, "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n")?;
        fs::write(
            &swaps,
            "Filename Type Size Used Priority\n/dev/disk/by-id/child partition 8 0 -2\n",
        )?;
        assert!(read()?.in_use);
        fs::write(
            &swaps,
            "Filename Type Size Used Priority\n/dev/unknown partition 8 0 -2\n",
        )?;
        assert_eq!(
            read().err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );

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
