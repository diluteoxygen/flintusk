use flintusk_image::{IsoLayout, detect_iso, validate_iso_volume};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};

/// Byte counts for a transfer that overwrites the entire target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FullTargetPlan {
    source_bytes: u64,
    zero_fill_bytes: u64,
    target_bytes: u64,
}

impl FullTargetPlan {
    /// Plan capacity for a preflighted image, preserving its stream position.
    /// Alignment is the target's physical sector size in bytes.
    /// Beyond final-sector padding, only a validated MBR hybrid may grow.
    pub fn new(
        source: &mut (impl Read + Seek),
        target_bytes: u64,
        alignment: u32,
    ) -> io::Result<Self> {
        if !matches!(alignment, 512 | 4096) || !target_bytes.is_multiple_of(u64::from(alignment)) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid target geometry",
            ));
        }
        let position = source.stream_position()?;
        let result = Self::calculate(source, target_bytes, alignment);
        source.seek(SeekFrom::Start(position))?;
        result
    }

    fn calculate(
        source: &mut (impl Read + Seek),
        target_bytes: u64,
        alignment: u32,
    ) -> io::Result<Self> {
        let source_bytes = source.seek(SeekFrom::End(0))?;
        if source_bytes == 0 {
            return Err(io::Error::new(ErrorKind::InvalidInput, "empty image"));
        }
        let padded = padded_size(source_bytes, alignment)?;
        let zero_fill_bytes = target_bytes.checked_sub(source_bytes).ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidInput, "image exceeds target capacity")
        })?;
        if zero_fill_bytes != 0 {
            if has_gpt_marker(source, source_bytes)? {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "GPT requires an exact target size",
                ));
            }
            if target_bytes > padded {
                if detect_iso(source)? != IsoLayout::Hybrid {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "larger targets require an MBR hybrid ISO",
                    ));
                }
                validate_iso_volume(source)?;
            }
        }
        Ok(Self {
            source_bytes,
            zero_fill_bytes,
            target_bytes,
        })
    }

    pub fn source_bytes(&self) -> u64 {
        self.source_bytes
    }

    /// Includes final-sector padding and every remaining target byte.
    pub fn zero_fill_bytes(&self) -> u64 {
        self.zero_fill_bytes
    }

    /// Extend the source hash with the planned zeros, preserving it on cancellation.
    pub fn hash_zero_fill(
        &self,
        hash: &mut blake3::Hasher,
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<()> {
        static ZEROS: [u8; 64 * 1024] = [0; 64 * 1024];
        let mut extended = hash.clone();
        let mut remaining = self.zero_fill_bytes;
        while remaining > 0 {
            if cancelled() {
                return Err(io::Error::new(ErrorKind::Interrupted, "cancelled"));
            }
            let length = remaining.min(ZEROS.len() as u64) as usize;
            extended.update(&ZEROS[..length]);
            remaining -= length as u64;
        }
        *hash = extended;
        Ok(())
    }

    pub fn target_bytes(&self) -> u64 {
        self.target_bytes
    }
}

fn has_gpt_marker(source: &mut (impl Read + Seek), source_bytes: u64) -> io::Result<bool> {
    source.rewind()?;
    let mut header = [0; 520];
    let length = source_bytes.min(header.len() as u64) as usize;
    source.read_exact(&mut header[..length])?;
    if &header[512..] == b"EFI PART"
        || header[446..510]
            .chunks_exact(16)
            .any(|entry| entry[4] == 0xee)
    {
        return Ok(true);
    }

    let Some(backup_offset) = source_bytes.checked_sub(512) else {
        return Ok(false);
    };
    source.seek(SeekFrom::Start(backup_offset))?;
    let mut signature = [0; 8];
    source.read_exact(&mut signature)?;
    Ok(&signature == b"EFI PART")
}

fn padded_size(source_bytes: u64, alignment: u32) -> io::Result<u64> {
    source_bytes
        .checked_next_multiple_of(u64::from(alignment))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "image padding overflows"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flintusk_image::build_gpt;
    use std::io::Cursor;

    fn hybrid() -> Vec<u8> {
        let mut bytes = vec![0; 20 * 2048];
        bytes[450] = 0x17;
        bytes[458] = 80;
        bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
        let primary = &mut bytes[16 * 2048..];
        primary[..7].copy_from_slice(b"\x01CD001\x01");
        primary[80..88].copy_from_slice(&[20, 0, 0, 0, 0, 0, 0, 20]);
        primary[120..132].copy_from_slice(&[1, 0, 0, 1, 1, 0, 0, 1, 0, 8, 8, 0]);
        let root = &mut primary[156..190];
        root[0] = 34;
        root[2..10].copy_from_slice(&[18, 0, 0, 0, 0, 0, 0, 18]);
        root[10..18].copy_from_slice(&[0, 8, 0, 0, 0, 0, 8, 0]);
        root[25] = 2;
        root[28..33].copy_from_slice(&[1, 0, 0, 1, 1]);
        primary[2048..2055].copy_from_slice(b"\xffCD001\x01");
        bytes
    }

    #[test]
    fn exact_and_sector_padded_images() {
        let mut bytes = [0; 1024];
        bytes[450] = 0x0c;
        bytes[454] = 1;
        bytes[458] = 1;
        bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
        let mut source = Cursor::new(bytes);
        let exact = FullTargetPlan::new(&mut source, 1024, 512).unwrap();
        assert_eq!(exact.source_bytes(), 1024);
        assert_eq!(exact.zero_fill_bytes(), 0);
        assert_eq!(exact.target_bytes(), 1024);
        let padded = FullTargetPlan::new(&mut source, 4096, 4096).unwrap();
        assert_eq!(padded.source_bytes(), 1024);
        assert_eq!(padded.zero_fill_bytes(), 3072);
        assert_eq!(padded.target_bytes(), 4096);
        assert!(FullTargetPlan::new(&mut source, 8192, 4096).is_err());
        assert!(FullTargetPlan::new(&mut source, 1024, 4096).is_err());
    }

    #[test]
    fn larger_hybrid_includes_padding_and_all_remaining_sectors() {
        let mut source = Cursor::new(hybrid());
        source.get_mut().extend([0; 512]);
        source.set_position(7);
        let plan = FullTargetPlan::new(&mut source, 65536, 4096).unwrap();
        assert_eq!(plan.source_bytes(), 41472);
        assert_eq!(plan.zero_fill_bytes(), 24064);
        assert_eq!(plan.target_bytes(), 65536);
        assert_eq!(source.position(), 7);
        assert!(FullTargetPlan::new(&mut source, 65537, 4096).is_err());
        assert!(FullTargetPlan::new(&mut source, 40960, 4096).is_err());
        assert_eq!(source.position(), 7);
    }

    #[test]
    fn zero_fill_digest_matches_full_target_bytes() {
        let mut expanded = hybrid();
        expanded.extend([0x7f; 512]);
        for (bytes, target, alignment) in [
            (vec![0x5a; 512], 512, 512),
            (vec![0x5a; 511], 512, 512),
            (vec![0x5a; 1025], 4096, 4096),
            (expanded, 256 * 1024, 4096),
        ] {
            let plan = FullTargetPlan::new(&mut Cursor::new(&bytes), target, alignment).unwrap();
            let mut hash = blake3::Hasher::new();
            hash.update(&bytes);
            plan.hash_zero_fill(&mut hash, || false).unwrap();

            let mut fixture = bytes;
            fixture.resize(target as usize, 0);
            assert_eq!(hash.finalize(), blake3::hash(&fixture));
        }
    }

    #[test]
    fn zero_fill_digest_cancels_before_and_between_chunks() {
        let bytes = hybrid();
        let plan = FullTargetPlan::new(&mut Cursor::new(&bytes), 256 * 1024, 4096).unwrap();
        for allowed_chunks in [0, 1] {
            let mut hash = blake3::Hasher::new();
            hash.update(&bytes);
            let mut checks = 0;
            let error = plan
                .hash_zero_fill(&mut hash, || {
                    checks += 1;
                    checks > allowed_chunks
                })
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Interrupted);
            assert_eq!(checks, allowed_chunks + 1);
            assert_eq!(hash.finalize(), blake3::hash(&bytes));
        }
    }

    #[test]
    fn expansion_requires_a_valid_mbr_hybrid() {
        for offset in [450, 458, 510, 16 * 2048 + 156, 16 * 2048 + 1] {
            let mut bytes = hybrid();
            bytes[offset] = 0;
            assert!(FullTargetPlan::new(&mut Cursor::new(bytes), 65536, 512).is_err());
        }
        let mut bytes = hybrid();
        bytes[512..520].copy_from_slice(b"EFI PART");
        assert!(FullTargetPlan::new(&mut Cursor::new(bytes), 65536, 512).is_err());
    }

    fn gpt_hybrid() -> Vec<u8> {
        let size = 2 * 1024 * 1024 + 512;
        let gpt = build_gpt(size as u64, [1; 16], [2; 16]).unwrap();
        let mut bytes = hybrid();
        bytes.resize(size, 0);
        bytes[..512].copy_from_slice(&gpt.protective_mbr);
        bytes[512..1024].copy_from_slice(&gpt.primary_header);
        bytes[1024..34 * 512].copy_from_slice(&gpt.partition_array);
        bytes[size - 33 * 512..size - 512].copy_from_slice(&gpt.partition_array);
        bytes[size - 512..].copy_from_slice(&gpt.backup_header);
        bytes
    }

    #[test]
    fn gpt_hybrid_requires_exact_capacity_even_for_padding() {
        let mut source = Cursor::new(gpt_hybrid());
        assert_eq!(detect_iso(&mut source).unwrap(), IsoLayout::Hybrid);
        let size = source.get_ref().len() as u64;
        assert!(FullTargetPlan::new(&mut source, size, 512).is_ok());
        assert!(FullTargetPlan::new(&mut source, size - 512, 512).is_err());
        assert!(FullTargetPlan::new(&mut source, size + 512, 512).is_err());
        assert!(FullTargetPlan::new(&mut source, size + 3584, 4096).is_err());
    }

    #[test]
    fn backup_gpt_alone_forbids_growth_and_padding() {
        let mut bytes = gpt_hybrid();
        bytes[..512].copy_from_slice(&hybrid()[..512]);
        bytes[512..520].fill(0);
        let size = bytes.len() as u64;
        let mut source = Cursor::new(bytes);
        source.set_position(7);
        assert!(FullTargetPlan::new(&mut source, size, 512).is_ok());
        assert_eq!(source.position(), 7);
        for (target, alignment) in [(size + 512, 512), (size + 3584, 4096)] {
            let error = FullTargetPlan::new(&mut source, target, alignment).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput);
            assert_eq!(source.position(), 7);
        }
    }

    #[test]
    fn short_source_can_be_padded() {
        let mut source = Cursor::new([0; 511]);
        source.set_position(7);
        let plan = FullTargetPlan::new(&mut source, 512, 512).unwrap();
        assert_eq!(plan.zero_fill_bytes(), 1);
        assert_eq!(source.position(), 7);
    }

    #[test]
    fn rejects_empty_lengths_and_unsupported_geometry() {
        assert!(FullTargetPlan::new(&mut Cursor::new([]), 512, 512).is_err());
        let mut source = Cursor::new([0; 512]);
        assert!(FullTargetPlan::new(&mut source, 0, 512).is_err());
        for alignment in [0, 1, 1024, 8192] {
            assert!(FullTargetPlan::new(&mut Cursor::new(hybrid()), 65536, alignment).is_err());
        }
    }

    #[test]
    fn checks_u64_boundaries_without_allocating_the_tail() {
        let max = u64::MAX - 4095;
        let plan = FullTargetPlan::new(&mut Cursor::new(hybrid()), max, 4096).unwrap();
        assert_eq!(plan.zero_fill_bytes(), max - 40960);
        assert_eq!(plan.target_bytes(), max);
        assert!(FullTargetPlan::new(&mut Cursor::new(hybrid()), u64::MAX, 4096).is_err());
        assert!(padded_size(max + 1, 4096).is_err());
        assert_eq!(padded_size(max - 1, 4096).unwrap(), max);
    }
}
