#[cfg(target_os = "linux")]
use flintusk_core::Device;
use flintusk_image::RawImage;
#[cfg(target_os = "linux")]
use flintusk_platform::{DeviceEnumerator, LinuxDevices};
use std::{env, path::Path, process::ExitCode};

#[cfg(target_os = "linux")]
fn device_line(device: &Device) -> String {
    let status = match device.refusal() {
        Some(reason) => format!("refused: {reason}"),
        None => "eligible".into(),
    };
    format!(
        "{}\t{} bytes\t{:?}\t{status}",
        device.id.escape_debug(),
        device.size_bytes,
        device.label
    )
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--version" => println!("flintusk {}", env!("CARGO_PKG_VERSION")),
        #[cfg(target_os = "linux")]
        [command] if command == "list" => match LinuxDevices.enumerate() {
            Ok(devices) => {
                for device in devices {
                    println!("{}", device_line(&device));
                }
            }
            Err(error) => {
                eprintln!("Cannot list devices: {error}");
                return ExitCode::FAILURE;
            }
        },
        [command, path] if command == "size" => match RawImage::inspect(Path::new(path)) {
            Ok(image) => println!("{}", image.size_bytes),
            Err(error) => {
                eprintln!("{}: {error}", Path::new(path).display());
                return ExitCode::FAILURE;
            }
        },
        _ => {
            let list = if cfg!(target_os = "linux") {
                "list | "
            } else {
                ""
            };
            eprintln!("Usage: flintusk {list}size <raw-image> | --version");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}

#[cfg(all(test, target_os = "linux"))]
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
            "/dev/sdb\t4096 bytes\t\"USB\\n\\u{1b}[31m\"\teligible"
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
