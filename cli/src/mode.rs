use flintusk_image::{
    InstallMode, IsoLayout, detect_iso, open_media_source, recommend_install_mode,
    validate_iso_volume,
};
use std::io::{self, Write};
use std::path::Path;

pub fn run(path: &Path) -> io::Result<()> {
    let mut source = open_media_source(path)?;
    let mode = match detect_iso(&mut source)? {
        IsoLayout::Hybrid => {
            // Partition bounds alone do not validate the declared ISO volume and root.
            validate_iso_volume(&mut source)?;
            "hybrid\traw-copy"
        }
        IsoLayout::Plain => {
            let install = recommend_install_mode(&mut source).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("plain ISO cannot be extracted: {error}"),
                )
            })?;
            if let InstallMode::Split(limit) = install {
                return writeln!(io::stdout(), "plain\twindows-extract\t--split {limit}");
            }
            "plain\twindows-extract"
        }
        IsoLayout::NotIso => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected an ISO9660 image",
            ));
        }
    };
    writeln!(io::stdout(), "{mode}")
}
