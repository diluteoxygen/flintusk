use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Component, Path};

fn unsafe_path() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidInput,
        "expected a regular path without links",
    )
}

/// Guard the empty, exclusive temporary file supplied to a new-image writer.
/// The caller is responsible for ownership and a stable length and mode.
pub fn check_empty_media_file(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || linked(&metadata)
        || metadata.len() != 0
        || crate::fat32::is_append_mode(file)?
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "expected an empty, non-append regular output file",
        ));
    }
    Ok(())
}

pub(crate) fn windows_path(path: &str) -> bool {
    let separator = ['\\', '/'];
    let tail = if path.as_bytes().get(1) == Some(&b':') {
        if !path.as_bytes()[0].is_ascii_alphabetic() || !path[2..].starts_with(separator) {
            return false;
        }
        &path[3..]
    } else if path.starts_with(separator) {
        return false;
    } else {
        path
    };
    !tail.is_empty()
        && !tail.ends_with('.')
        && tail.split(separator).all(|component| {
            if component == "." {
                return true;
            }
            if component.is_empty()
                || component.ends_with([' ', '.'])
                || component
                    .chars()
                    .any(|c| c.is_control() || ":*?\"<>|".contains(c))
            {
                return false;
            }
            let base = component
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_ascii_uppercase();
            if matches!(
                base.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
            ) {
                return false;
            }
            !["COM", "LPT"].into_iter().any(|prefix| {
                base.strip_prefix(prefix).is_some_and(|n| {
                    matches!(
                        n,
                        "0" | "1"
                            | "2"
                            | "3"
                            | "4"
                            | "5"
                            | "6"
                            | "7"
                            | "8"
                            | "9"
                            | "\u{b9}"
                            | "\u{b2}"
                            | "\u{b3}"
                    )
                })
            })
        })
}

fn linked(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

fn check_parent(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    if !path.to_str().is_some_and(windows_path) {
        return Err(unsafe_path());
    }
    if path.file_name().is_none() || path.components().any(|p| p == Component::ParentDir) {
        return Err(unsafe_path());
    }
    let parents: Vec<_> = path.ancestors().skip(1).collect();
    for parent in parents
        .into_iter()
        .rev()
        .filter(|p| !p.as_os_str().is_empty())
    {
        let metadata = fs::symlink_metadata(parent)?;
        if linked(&metadata) || !metadata.is_dir() {
            return Err(unsafe_path());
        }
    }
    Ok(())
}

/// Open only a regular file below stable, caller-controlled directories.
/// Does not decode containers. The caller must ensure the file stays stable.
pub fn open_media_source(path: &Path) -> io::Result<File> {
    open_regular(path, false)
}

/// Keep the returned handle alive until verification. On Unix also recheck
/// change time and content: there is no equivalent mandatory sharing mode.
pub fn open_flash_source(path: &Path) -> io::Result<File> {
    open_regular(path, true)
}

fn open_regular(path: &Path, flash: bool) -> io::Result<File> {
    check_parent(path)?;
    let before = fs::symlink_metadata(path)?;
    if linked(&before) || !before.is_file() {
        return Err(unsafe_path());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        if flash {
            options.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
        }
    }
    let file = options.open(path)?;
    let after = file.metadata()?;
    if linked(&after) || !after.is_file() {
        return Err(unsafe_path());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || (flash && after.nlink() != 1)
        {
            return Err(unsafe_path());
        }
    }
    #[cfg(windows)]
    if flash {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file owns this handle and the output lives through the call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.nNumberOfLinks != 1 {
            return Err(unsafe_path());
        }
    }
    Ok(file)
}

/// Check a proposed new output. Still use exclusive creation/publication.
/// The parent and all its ancestors must be trusted and remain stable.
pub fn check_new_media_path(path: &Path) -> io::Result<()> {
    check_parent(path)?;
    match fs::symlink_metadata(path) {
        Ok(_) => Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "output already exists",
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_path_policy_is_lexical() {
        for name in [
            r"\\?\C:\temp\out",
            r"\\.\disk",
            r"\??\test",
            r"\\host\share\a",
            r"C:relative",
            "file:stream",
            "a/NUL.txt",
            "prn",
            "con .txt",
            "COM1.log",
            "lpt\u{b2}",
            "AUX.",
            "trailing ",
            "a/../b",
            "CONOUT$",
            r"C:\dir\out.img:stream",
            r"dir\.",
            r"C:\dir\COM1.txt\out",
            "a//b",
            "file::$DATA",
            "CONIN$.txt",
            "LPT9   .log",
            "dir/\0file",
        ] {
            assert!(!windows_path(name), "{name}");
        }
        for name in [
            r"C:\dir\a.img",
            r".\normal.wim",
            "INPUT.ISO",
            "folder/com10",
        ] {
            assert!(windows_path(name), "{name}");
        }
    }
}
