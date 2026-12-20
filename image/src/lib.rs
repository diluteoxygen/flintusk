use std::io;
use std::num::NonZeroU64;
use std::path::Path;

#[derive(Debug, Clone, Copy)]
pub struct RawImage {
    pub size_bytes: NonZeroU64,
}

impl RawImage {
    pub fn inspect(path: &Path) -> io::Result<Self> {
        let metadata = path.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        let size_bytes = NonZeroU64::new(metadata.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "image is empty"))?;
        Ok(Self { size_bytes })
    }
}
