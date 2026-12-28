#[cfg(any(target_os = "linux", windows))]
use flintusk_core::Device;
use flintusk_image::RawImage;
#[cfg(any(target_os = "linux", windows))]
use flintusk_platform::{DeviceEnumerator, HostDevices, WRITE_BLOCKER};
use std::{
    env,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

#[cfg(any(target_os = "linux", windows))]
mod flash;
mod media;
mod mode;

fn usage() -> String {
    let text = media::usage() + "flintusk mode <iso>\n";
    #[cfg(any(target_os = "linux", windows))]
    let text = {
        let mut text = text + "flintusk flash <raw-image> <device-id> (destructive, interactive)\n";
        if let Some(reason) = WRITE_BLOCKER {
            text.push_str(reason);
            text.push('\n');
        }
        text
    };
    text
}

#[cfg(any(target_os = "linux", windows))]
fn device_line(device: &Device) -> String {
    let status = match device.refusal() {
        Some(reason) => format!("refused: {reason}"),
        None => match WRITE_BLOCKER {
            Some(reason) => format!("refused: {reason}"),
            None => "eligible".into(),
        },
    };
    format!(
        "{}\t{} bytes\t{:?}\t{status}",
        device.id.escape_debug(),
        device.size_bytes,
        device.label
    )
}

fn source_error(path: &Path, error: io::Error) -> ExitCode {
    let mut name = String::new();
    for ch in path.to_string_lossy().chars() {
        if ch.is_control() {
            name.extend(ch.escape_debug());
        } else {
            name.push(ch);
        }
    }
    let _ = writeln!(io::stderr(), "{name}: {error}");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        [flag] if flag == "--version" => {
            writeln!(io::stdout(), "flintusk {}", env!("CARGO_PKG_VERSION"))
        }
        [flag] if flag == "--help" => write!(io::stdout(), "{}", usage()),
        #[cfg(any(target_os = "linux", windows))]
        [command] if command == "list" => match HostDevices.enumerate() {
            Ok(devices) => {
                let mut out = io::stdout().lock();
                devices
                    .iter()
                    .try_for_each(|device| writeln!(out, "{}", device_line(device)))
            }
            Err(error) => {
                let _ = writeln!(io::stderr(), "Cannot list devices: {error}");
                return ExitCode::FAILURE;
            }
        },
        #[cfg(any(target_os = "linux", windows))]
        [command, path, id] if command == "flash" => flash::run(Path::new(path), id),
        [command, path] if command == "mode" => {
            let path = Path::new(path);
            match mode::classify(path) {
                Ok(mode) => writeln!(io::stdout(), "{mode}"),
                Err(error) => return source_error(path, error),
            }
        }
        [command, path] if command == "size" => match RawImage::inspect(Path::new(path)) {
            Ok(image) => writeln!(io::stdout(), "{}", image.size_bytes),
            Err(error) => return source_error(Path::new(path), error),
        },
        _ => {
            let Some(command) = media::parse(&args) else {
                let _ = write!(io::stderr(), "{}", usage());
                return ExitCode::from(2);
            };
            command.run()
        }
    };
    if let Err(error) = result {
        let _ = writeln!(io::stderr(), "flintusk: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests {
    use super::*;

    #[test]
    fn list_keeps_each_device_on_one_line() {
        let mut device = Device {
            id: "/dev/sdb".into(),
            label: "USB\n\x1b[31m".into(),
            size_bytes: 4096,
            removable: true,
            mounted: false,
            system: false,
            unavailable: None,
        };
        assert_eq!(
            device_line(&device),
            format!(
                "/dev/sdb\t4096 bytes\t\"USB\\n\\u{{1b}}[31m\"\trefused: {}",
                WRITE_BLOCKER.unwrap()
            )
        );
        let refused = |disk: &Device, reason: &str| {
            assert!(device_line(disk).ends_with(&format!("\trefused: {reason}")));
        };
        device.size_bytes = 0;
        refused(&device, "zero capacity");
        device.removable = false;
        refused(&device, "fixed disk");
        use flintusk_core::AccessError;
        device.unavailable = Some(AccessError::ReadOnly);
        refused(&device, "read-only");
        device.unavailable = Some(AccessError::InUse);
        refused(&device, "in use");
        device.mounted = true;
        refused(&device, "mounted");
        device.system = true;
        refused(&device, "system disk");
    }
}
