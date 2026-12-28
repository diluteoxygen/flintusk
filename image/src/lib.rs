use ruzstd::decoding::{FrameDecoder, StreamingDecoder};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::num::NonZeroU64;
use std::path::Path;
mod fat32;
mod install;
mod iso;
mod partition;
mod regular;
mod transfer;
mod wim;
pub use fat32::batch::Fat32CommitError;
pub use fat32::names::Fat32Names;
pub use fat32::{
    Fat32Allocation, Fat32DataWriter, Fat32Layout, allocate_fat32, create_fat32_directory,
    create_fat32_entry, create_fat32_root_directory, create_fat32_root_entry,
    extract_iso_file_to_fat32, extract_iso_file_to_fat32_directory, extract_uefi_x64_to_fat32,
    extract_windows_boot_wim_to_fat32, extract_windows_install_wim_to_fat32, fat32_layout,
    format_fat32,
};
pub use install::{
    DEFAULT_PART_BYTES, InstallMode, MediaEntry, WindowsFiles, WindowsImagePlan, WindowsOptions,
    WindowsPlan, create_windows_image, install_windows_media, plan_media_image, plan_windows_media,
    recommend_install_mode,
};
pub use iso::tree::{IsoTreeEntry, read_iso_tree};
pub use iso::{
    IsoEntry, IsoFileExtents, IsoLayout, copy_iso_file, detect_iso, find_uefi_x64,
    find_windows_boot_wim, find_windows_install_wim, find_windows_install_wim_extents,
    plan_windows_install_wim_split, read_iso_directory, read_iso_file, read_iso_root,
    validate_iso_volume,
};
pub use partition::disk::{DiskFormat, DiskLayout, inspect_media_image};
pub use partition::{GptLayout, build_gpt, build_mbr};
pub use regular::{
    check_empty_media_file, check_new_media_path, open_flash_source, open_media_source,
};
pub use transfer::{MediaObserver, MediaPhase, MediaProgress};
pub use wim::output::{
    WimDirectory, WimFile, WimManifest, WimSink, plan_wim_output, write_wim_split,
};
pub use wim::{
    WimHeader, WimResource, WimResourcePlacement, WimSplitPart, plan_wim_split,
    plan_wim_split_with_integrity, read_wim_header, validate_wim_integrity_table,
    validate_wim_lookup_table, visit_wim_integrity_digests, wim_integrity_chunks,
};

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

#[cfg(test)]
mod tests;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Detect the encoding by magic bytes. Read to EOF to validate stream checksums.
pub fn open(path: &Path) -> io::Result<Box<dyn Read + Send>> {
    RawImage::inspect(path)?;
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    let mut source = BufReader::new(file);
    Ok(match source.fill_buf()? {
        [] => return Err(invalid("image is empty")),
        [0x1f, 0x8b, ..] => Box::new(flate2::bufread::MultiGzDecoder::new(source)),
        [0xfd, b'7', b'z', b'X', b'Z', 0, ..] => Box::new(lzma_rust2::XzReader::new(source, true)),
        [b'B', b'Z', b'h', ..] => Box::new(bzip2::bufread::MultiBzDecoder::new(source)),
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Box::new(Zstd {
            stream: StreamingDecoder::new(source).map_err(io::Error::other)?,
            decoded: 0,
        }),
        [b'P', b'K', 3, 4, ..] | [b'P', b'K', 5, 6, ..] => Box::new(zip_image(source)?),
        _ => Box::new(source),
    })
}

struct Zstd {
    stream: StreamingDecoder<BufReader<File>, FrameDecoder>,
    decoded: u64,
}

impl Read for Zstd {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.stream.read(buf)?;
            self.decoded = self
                .decoded
                .checked_add(n as u64)
                .ok_or_else(|| invalid("zstd frame length overflow"))?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            let frame = &self.stream.decoder;
            if frame.content_size() != 0 && frame.content_size() != self.decoded {
                return Err(invalid("zstd frame length mismatch"));
            }
            if let Some(sum) = frame.get_checksum_from_data()
                && Some(sum) != frame.get_calculated_checksum()
            {
                return Err(invalid("zstd checksum mismatch"));
            }
            if self.stream.get_mut().fill_buf()?.is_empty() {
                return Ok(0);
            }
            let mut next = FrameDecoder::new();
            next.init(self.stream.get_mut()).map_err(io::Error::other)?;
            self.stream.decoder = next;
            self.decoded = 0;
        }
    }
}

type ZipEntry = io::Take<BufReader<File>>;

enum ZipData {
    Stored(ZipEntry),
    Deflated(flate2::read::DeflateDecoder<ZipEntry>),
}

struct ZipImage {
    data: ZipData,
    compressed_size: u64,
    remaining: u64,
    expected: u32,
    crc: crc32fast::Hasher,
}

fn zip_image(source: BufReader<File>) -> io::Result<ZipImage> {
    let mut archive = zip::ZipArchive::new(source)?;
    if archive.len() != 1 {
        return Err(invalid("expected one file in zip archive"));
    }
    let entry = archive.by_index_raw(0)?;
    if !entry.is_file() || entry.encrypted() {
        return Err(invalid("expected an unencrypted file in zip archive"));
    }
    let offset = entry
        .data_start()
        .ok_or_else(|| invalid("missing zip data offset"))?;
    let size = entry.compressed_size();
    let method = entry.compression();
    let remaining = entry.size();
    let expected = entry.crc32();
    drop(entry);
    let mut source = archive.into_inner();
    source.seek(SeekFrom::Start(offset))?;
    let data = source.take(size);
    Ok(ZipImage {
        data: match method {
            zip::CompressionMethod::Stored => ZipData::Stored(data),
            zip::CompressionMethod::Deflated => {
                ZipData::Deflated(flate2::read::DeflateDecoder::new(data))
            }
            _ => return Err(invalid("unsupported zip compression method")),
        },
        compressed_size: size,
        remaining,
        expected,
        crc: crc32fast::Hasher::new(),
    })
}

impl Read for ZipImage {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = match &mut self.data {
            ZipData::Stored(data) => data.read(buf)?,
            ZipData::Deflated(decoder) => decoder.read(buf)?,
        };
        self.remaining = self
            .remaining
            .checked_sub(n as u64)
            .ok_or_else(|| invalid("zip entry exceeds declared length"))?;
        self.crc.update(&buf[..n]);
        if n > 0 || buf.is_empty() {
            return Ok(n);
        }
        if let ZipData::Deflated(decoder) = &self.data
            && decoder.total_in() != self.compressed_size
        {
            return Err(invalid("zip entry compressed length mismatch"));
        }
        if self.remaining != 0 || self.crc.clone().finalize() != self.expected {
            return Err(invalid("zip entry length or checksum mismatch"));
        }
        Ok(n)
    }
}
