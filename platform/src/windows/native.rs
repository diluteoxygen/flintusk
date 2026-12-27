use super::{
    Backend, Disk, Snapshot, Volume, context, denied, invalid, mount_state, no_proof, wire,
};
use std::{
    ffi::c_void,
    fs::{File, OpenOptions},
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_NO_MORE_FILES, ERROR_UNRECOGNIZED_VOLUME, ERROR_WRITE_PROTECT, HANDLE,
        INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::{
        FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetFinalPathNameByHandleW,
        GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, GetVolumePathNamesForVolumeNameW,
        IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, QueryDosDeviceW, VOLUME_NAME_GUID,
    },
    System::{
        IO::DeviceIoControl,
        Ioctl::{
            FSCTL_IS_VOLUME_MOUNTED, FSCTL_LOCK_VOLUME, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            IOCTL_DISK_GET_DRIVE_LAYOUT_EX, IOCTL_DISK_IS_WRITABLE, IOCTL_STORAGE_CHECK_VERIFY2,
            IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_QUERY_PROPERTY,
        },
        ProcessStatus::{ENUM_PAGE_FILE_INFORMATION, EnumPageFilesW},
        SystemInformation::GetSystemWindowsDirectoryW,
    },
};

pub(super) struct Windows;

fn query(path: &str) -> io::Result<File> {
    // Metadata only: never retry with GENERIC_WRITE or attempt elevation.
    OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)
        .map_err(|e| context("cannot query Windows disk or volume", e))
}

fn ioctl(file: &File, code: u32, input: &[u8], size: u32) -> io::Result<Vec<u8>> {
    let mut output = vec![0; size as usize];
    let mut returned = 0;
    let input_size = u32::try_from(input.len()).map_err(|_| invalid("IOCTL input too large"))?;
    // SAFETY: File owns a synchronous handle. Both byte buffers stay alive
    // and disjoint through completion; lengths are in bytes, zero means no
    // buffer, returned is writable and no overlapped state is retained.
    let result = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            if input.is_empty() {
                ptr::null()
            } else {
                input.as_ptr().cast()
            },
            input_size,
            if size == 0 {
                ptr::null_mut()
            } else {
                output.as_mut_ptr().cast()
            },
            size,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    if returned > size {
        return Err(invalid("invalid Windows storage response length"));
    }
    output.truncate(returned as usize);
    Ok(output)
}

fn property(file: &File, property: u8) -> io::Result<Vec<u8>> {
    // STORAGE_PROPERTY_QUERY, PropertyStandardQuery and no extra parameters.
    let mut input = [0; 12];
    input[0] = property;
    ioctl(file, IOCTL_STORAGE_QUERY_PROPERTY, &input, 65536)
}

fn disk_path(number: u32) -> String {
    format!(r"\\.\PhysicalDrive{number}")
}

fn disk_numbers() -> io::Result<Vec<u32>> {
    let mut buffer = vec![0u16; 65536];
    // SAFETY: null requests the MULTI_SZ of all DOS device names. The
    // writable buffer is sized in UTF-16 units and lives through the call.
    let n = unsafe { QueryDosDeviceW(ptr::null(), buffer.as_mut_ptr(), buffer.len() as u32) };
    if n == 0 {
        return Err(context(
            "cannot list physical disks",
            io::Error::last_os_error(),
        ));
    }
    let mut numbers = Vec::new();
    for entry in buffer[..n as usize].split(|c| *c == 0) {
        let name = wide_string(entry)?.to_ascii_lowercase();
        if let Some(suffix) = name.strip_prefix("physicaldrive") {
            let number = suffix
                .parse::<u32>()
                .ok()
                .filter(|n| n.to_string() == suffix)
                .ok_or_else(|| invalid("ambiguous physical drive name"))?;
            numbers.push(number);
        }
    }
    numbers.sort_unstable();
    Ok(numbers)
}

fn wide_string(s: &[u16]) -> io::Result<String> {
    String::from_utf16(s).map_err(|_| invalid("invalid Windows storage name"))
}

fn terminated(s: &[u16]) -> io::Result<&[u16]> {
    let end = s
        .iter()
        .position(|c| *c == 0)
        .ok_or_else(|| invalid("unterminated Windows storage name"))?;
    Ok(&s[..=end])
}

fn volume_name(name: &[u16]) -> io::Result<String> {
    let name = terminated(name)?;
    let text = wide_string(&name[..name.len() - 1])?;
    let guid = text
        .strip_prefix(r"\\?\Volume{")
        .and_then(|s| s.strip_suffix("}\\"))
        .filter(|s| {
            s.len() == 36
                && s.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
        })
        .ok_or_else(|| invalid("expected a Windows volume GUID"))?;
    // Volume handles use the GUID *without* the trailing root separator.
    Ok(format!(r"\\?\Volume{{{}}}", guid.to_ascii_lowercase()))
}

fn containing_volume(path: &[u16]) -> io::Result<String> {
    let path = terminated(path)?;
    let mut root = vec![0; 32768];
    let mut volume = [0; 128];
    // SAFETY: path is terminated, root is writable in UTF-16 units, and
    // neither pointer escapes this synchronous query.
    if unsafe { GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let root = terminated(&root)?;
    // SAFETY: terminated root stays alive and the output count matches
    // the disjoint writable UTF-16 volume buffer.
    if unsafe {
        GetVolumeNameForVolumeMountPointW(root.as_ptr(), volume.as_mut_ptr(), volume.len() as u32)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    volume_name(&volume)
}

fn boot_volume() -> io::Result<String> {
    let mut directory = vec![0; 32768];
    // SAFETY: directory is writable for the supplied number of UTF-16 units.
    let n = unsafe { GetSystemWindowsDirectoryW(directory.as_mut_ptr(), directory.len() as u32) };
    if n == 0 || n as usize >= directory.len() {
        return Err(invalid("cannot identify the Windows directory volume"));
    }
    containing_volume(&directory)
}

unsafe extern "system" fn pagefile(
    context: *mut c_void,
    _: *mut ENUM_PAGE_FILE_INFORMATION,
    filename: *const u16,
) -> i32 {
    // SAFETY: EnumPageFilesW synchronously passes the exclusive context
    // from pagefile_volumes and a borrowed, NUL-terminated filename.
    let result = unsafe { &mut *context.cast::<io::Result<Vec<String>>>() };
    if filename.is_null() {
        *result = Err(invalid("missing pagefile name"));
        return 0;
    }
    for n in 0..32768 {
        // SAFETY: scan stops at the first terminator within the API string.
        if unsafe { *filename.add(n) } == 0 {
            // SAFETY: all n+1 units above were readable during this callback.
            let path = unsafe { std::slice::from_raw_parts(filename, n + 1) };
            let path = path.strip_prefix(&[92, 63, 63, 92]).unwrap_or(path); // \??\
            if path.len() < 4 || path[1] != 58 || path[2] != 92 {
                break;
            }
            match containing_volume(path) {
                Ok(name) => {
                    if let Ok(names) = result {
                        names.push(name);
                        return 1;
                    }
                }
                Err(e) => *result = Err(e),
            }
            return 0;
        }
    }
    *result = Err(invalid("cannot resolve active Windows pagefile path"));
    0
}

fn pagefile_volumes() -> io::Result<Vec<String>> {
    let mut names: io::Result<Vec<String>> = Ok(Vec::new());
    // SAFETY: the context is exclusively borrowed until this synchronous
    // enumeration returns. The callback copies names, not borrowed pointers.
    let ok = unsafe { EnumPageFilesW(Some(pagefile), ptr::from_mut(&mut names).cast()) };
    if ok == 0 && names.is_ok() {
        return Err(context(
            "cannot enumerate pagefiles",
            io::Error::last_os_error(),
        ));
    }
    names
}

struct Search(HANDLE);

impl Drop for Search {
    fn drop(&mut self) {
        // SAFETY: this owns exactly one successful FindFirstVolumeW search
        // handle, which must be closed by FindVolumeClose, not CloseHandle.
        unsafe { FindVolumeClose(self.0) };
    }
}

fn mounted(file: &File, name: &[u16]) -> io::Result<bool> {
    let mut paths = vec![0u16; 32768];
    let mut length = 0;
    // SAFETY: name is a terminated volume root including its separator.
    // paths is a separate output MULTI_SZ and length is writable.
    if unsafe {
        GetVolumePathNamesForVolumeNameW(
            terminated(name)?.as_ptr(),
            paths.as_mut_ptr(),
            paths.len() as u32,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    mount_state(&paths, length, || {
        match ioctl(file, FSCTL_IS_VOLUME_MOUNTED, &[], 0) {
            Ok(_) => Ok(true),
            Err(e) if e.raw_os_error() == Some(ERROR_UNRECOGNIZED_VOLUME as i32) => Ok(false),
            Err(e) => Err(e),
        }
    })
}

fn volumes() -> io::Result<Vec<Volume>> {
    let boot = boot_volume()?;
    let pagefiles = pagefile_volumes()?;
    let mut all = Vec::new();
    let mut buf = [0u16; 128];
    // SAFETY: writable UTF-16 buffer; successful search ownership moves
    // immediately into Search for cleanup on every return path.
    let handle = unsafe { FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let search = Search(handle);
    loop {
        let name = volume_name(&buf)?;
        let file = query(&name)?;
        let bytes = ioctl(&file, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], 65536)
            .map_err(|e| context("cannot inspect volume extents", e))?;
        all.push(Volume {
            boot: name == boot,
            pagefile: pagefiles.contains(&name),
            name,
            extents: wire::extents(&bytes)?,
            mounted: mounted(&file, &buf)?,
        });
        // SAFETY: Search still owns the valid handle. The previous volume
        // data has been copied; buf is exclusively writable again.
        if unsafe { FindNextVolumeW(search.0, buf.as_mut_ptr(), buf.len() as u32) } == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
                return Err(e);
            }
            break;
        }
    }
    if !all.iter().any(|v| v.boot) || pagefiles.iter().any(|p| !all.iter().any(|v| v.name == *p)) {
        return Err(invalid("boot or pagefile volume missing from disk map"));
    }
    Ok(all)
}

impl Backend for Windows {
    type Lease = ();
    type Lock = File;
    type Handle = File;

    fn snapshot(&self) -> io::Result<Snapshot> {
        Snapshot::discover(
            || {
                disk_numbers()?
                    .into_iter()
                    .map(|number| {
                        let file = query(&disk_path(number))?;
                        self.inspect(&file, number)
                            .map_err(|e| context("cannot inspect physical disk", e))
                    })
                    .collect()
            },
            volumes,
        )
    }

    fn protect(&self, _: &Disk, _: &[Volume]) -> io::Result<Self::Lease> {
        // CHECK_VERIFY2's counter can restart on reconnection. A share-zero
        // disk open plus FSCTL_LOCK_VOLUME cannot exclude every preexisting
        // raw partition writer. Never even request write access without an
        // OS-backed generation and disk-wide exclusion lease.
        Err(no_proof())
    }

    fn lock(&self, volume: &Volume) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&volume.name)
            .map_err(|e| context("cannot open Windows volume for locking", e))?;
        let bytes = ioctl(&file, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], 65536)?;
        if wire::extents(&bytes)? != volume.extents {
            return Err(denied("volume extents changed before lock"));
        }
        // FSCTL_LOCK_VOLUME is released by closing this very handle. No
        // dismount/offline request, duplicate handle or unlock-by-path.
        ioctl(&file, FSCTL_LOCK_VOLUME, &[], 0)
            .map_err(|e| context("cannot lock volume; it may be in use", e))?;
        Ok(file)
    }

    fn open(&self, number: u32) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH)
            .open(disk_path(number))
            .map_err(|e| context("cannot obtain exclusive Windows disk access", e))
    }

    fn inspect(&self, file: &File, number: u32) -> io::Result<Disk> {
        let address = ioctl(file, IOCTL_STORAGE_GET_DEVICE_NUMBER, &[], 12)?;
        if wire::dword(&address, 0)? != 7 // FILE_DEVICE_DISK
            || wire::dword(&address, 4)? != number
            || wire::dword(&address, 8)? != 0
        {
            return Err(invalid("not the selected whole physical disk"));
        }
        let desc = wire::descriptor(&property(file, 0)?)?;
        let geometry = ioctl(file, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], 4096)?;
        let (capacity, logical, physical, removable) =
            wire::geometry(&geometry, &property(file, 6)?)?;
        let layout = ioctl(file, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], 65536)?;
        let writable = match ioctl(file, IOCTL_DISK_IS_WRITABLE, &[], 0) {
            Ok(_) => true,
            Err(e) if e.raw_os_error() == Some(ERROR_WRITE_PROTECT as i32) => false,
            Err(e) => return Err(e),
        };
        let generation = ioctl(file, IOCTL_STORAGE_CHECK_VERIFY2, &[], 4)
            .ok()
            .and_then(|bytes| wire::dword(&bytes, 0).ok());
        Ok(Disk {
            number,
            serial: desc.serial,
            label: desc.label,
            generation,
            usb: desc.usb,
            removable: desc.removable && removable,
            writable,
            capacity,
            logical,
            physical,
            layout: wire::layout(&layout, capacity)?,
        })
    }

    fn source_disk(&self, source: &File) -> io::Result<u32> {
        let mut name = vec![0u16; 32768];
        // SAFETY: the borrowed source remains open; capacity is in UTF-16
        // units. No pointer is retained after this synchronous query.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                source.as_raw_handle(),
                name.as_mut_ptr(),
                name.len() as u32,
                VOLUME_NAME_GUID,
            )
        } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n >= name.len() {
            return Err(invalid("source volume name truncated"));
        }
        let end = name[..n]
            .windows(2)
            .position(|pair| pair == [b'}' as u16, b'\\' as u16])
            .ok_or_else(|| invalid("source has no local volume GUID"))?;
        name[end + 2] = 0;
        let volume = query(&volume_name(&name)?)?;
        let bytes = ioctl(&volume, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], 65536)?;
        let extents = wire::extents(&bytes)?;
        match extents.as_slice() {
            [(disk, _, length)] if *length != 0 => Ok(*disk),
            _ => Err(invalid("ambiguous source disk mapping")),
        }
    }

    fn sync(&self, handle: &File) -> io::Result<()> {
        handle.sync_all()
    }
}
