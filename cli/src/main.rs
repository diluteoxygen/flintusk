use flintusk_image::RawImage;
use std::{env, path::Path, process::ExitCode};

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--version" => println!("flintusk {}", env!("CARGO_PKG_VERSION")),
        [command, path] if command == "size" => match RawImage::inspect(Path::new(path)) {
            Ok(image) => println!("{}", image.size_bytes),
            Err(error) => {
                eprintln!("{}: {error}", Path::new(path).display());
                return ExitCode::FAILURE;
            }
        },
        _ => {
            eprintln!("Usage: flintusk size <raw-image> | --version");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}
