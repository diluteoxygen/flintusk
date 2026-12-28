use flintusk_image::{
    InstallMode, IsoLayout, detect_iso, open_media_source, recommend_install_mode,
    validate_iso_volume,
};
use std::io;
use std::path::Path;

pub fn classify(path: &Path) -> io::Result<String> {
    let mut source = open_media_source(path)?;
    match detect_iso(&mut source)? {
        IsoLayout::Hybrid => {
            // Partition bounds alone do not validate the declared ISO volume and root.
            validate_iso_volume(&mut source)?;
            Ok("hybrid\traw-copy".into())
        }
        IsoLayout::Plain => {
            let install = recommend_install_mode(&mut source).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("plain ISO cannot be extracted: {error}"),
                )
            })?;
            if let InstallMode::Split(limit) = install {
                return Ok(format!("plain\twindows-extract\t--split {limit}"));
            }
            Ok("plain\twindows-extract".into())
        }
        IsoLayout::NotIso => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected an ISO9660 image",
        )),
    }
}
