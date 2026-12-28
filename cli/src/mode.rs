use flintusk_image::{
    IsoLayout, WindowsOptions, detect_iso, open_media_source, plan_windows_media, read_iso_root,
};
use std::io::{self, Write};
use std::path::Path;

pub fn run(path: &Path) -> io::Result<()> {
    let mut source = open_media_source(path)?;
    let mode = match detect_iso(&mut source)? {
        IsoLayout::Hybrid => {
            // Partition bounds alone do not validate the declared ISO volume and root.
            read_iso_root(&mut source)?;
            "hybrid\traw-copy"
        }
        IsoLayout::Plain => {
            // Planning validates the installer without serializing a split set or its GUID.
            plan_windows_media(&mut source, WindowsOptions::new([1; 16])).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("plain ISO cannot be extracted: {error}"),
                )
            })?;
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
