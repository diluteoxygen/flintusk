use flintusk_image::{IsoLayout, detect_iso, validate_iso_volume};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};

const CHUNK_BYTES: usize = 64 * 1024;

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
        static ZEROS: [u8; CHUNK_BYTES] = [0; CHUNK_BYTES];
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

    /// Stream a source positioned at its start, then zeros through target capacity.
    /// Each read returns at most 64 KiB. Cancellation and errors end the transfer.
    pub fn reader<'a>(
        &self,
        source: impl Read + 'a,
        cancelled: impl FnMut() -> bool + 'a,
    ) -> impl Read + 'a {
        FullTargetReader {
            source,
            source_left: self.source_bytes,
            zeros_left: self.zero_fill_bytes,
            cancelled,
            failed: false,
        }
    }
}

struct FullTargetReader<R, C> {
    source: R,
    source_left: u64,
    zeros_left: u64,
    cancelled: C,
    failed: bool,
}

impl<R: Read, C: FnMut() -> bool> FullTargetReader<R, C> {
    fn check_cancel(&mut self) -> io::Result<()> {
        if (self.cancelled)() {
            // Read helpers retry Interrupted automatically.
            return Err(io::Error::other("cancelled"));
        }
        Ok(())
    }

    fn fill(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut used = 0;
        while used < buffer.len() && self.source_left > 0 {
            self.check_cancel()?;
            let limit = self.source_left.min((buffer.len() - used) as u64) as usize;
            let count = self.source.read(&mut buffer[used..used + limit])?;
            if count == 0 {
                return Err(io::Error::new(ErrorKind::UnexpectedEof, "source truncated"));
            }
            if count > limit {
                return Err(io::Error::new(ErrorKind::InvalidData, "invalid read count"));
            }
            used += count;
            self.source_left -= count as u64;
            if self.source_left == 0 {
                self.check_cancel()?;
                if self.source.read(&mut [0])? != 0 {
                    return Err(io::Error::new(ErrorKind::InvalidData, "source grew"));
                }
            }
        }
        let zeros = self.zeros_left.min((buffer.len() - used) as u64) as usize;
        if zeros > 0 {
            self.check_cancel()?;
            buffer[used..used + zeros].fill(0);
            self.zeros_left -= zeros as u64;
        }
        Ok(used + zeros)
    }
}

impl<R: Read, C: FnMut() -> bool> Read for FullTargetReader<R, C> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.failed {
            return Err(io::Error::other("full-target reader failed"));
        }
        let length = buffer.len().min(CHUNK_BYTES);
        let result = self.fill(&mut buffer[..length]);
        self.failed = result.is_err();
        result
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

    let mut signature = [0; 8];
    for offset in [
        source_bytes.checked_sub(512),
        Some(4096),
        source_bytes.checked_sub(4096),
    ]
    .into_iter()
    .flatten()
    {
        if source_bytes.saturating_sub(offset) < signature.len() as u64 {
            continue;
        }
        source.seek(SeekFrom::Start(offset))?;
        source.read_exact(&mut signature)?;
        if &signature == b"EFI PART" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn padded_size(source_bytes: u64, alignment: u32) -> io::Result<u64> {
    source_bytes
        .checked_next_multiple_of(u64::from(alignment))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "image padding overflows"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{Options, Phase, Progress, write_checked};
    use flintusk_core::Device;
    use flintusk_image::build_gpt;
    use flintusk_platform::RawDevice;
    use std::fs::File;
    use std::io::{Cursor, Write};
    use std::sync::atomic::{AtomicBool, Ordering};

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
    fn reader_matches_padded_fixture_and_planned_digest() {
        let mut expanded = hybrid();
        expanded.extend([0x7f; 512]);
        for (bytes, target) in [
            (vec![0x5a; 4096], 4096),
            (vec![0x5a; 1025], 4096),
            (expanded, 256 * 1024),
        ] {
            let plan = FullTargetPlan::new(&mut Cursor::new(&bytes), target, 4096).unwrap();
            let mut hash = blake3::Hasher::new();
            hash.update(&bytes);
            plan.hash_zero_fill(&mut hash, || false).unwrap();

            let mut fixture = bytes.clone();
            fixture.resize(target as usize, 0);
            let mut source = Cursor::new(bytes);
            let mut reader = plan.reader(&mut source, || false);
            let mut output = Vec::new();
            let mut buffer = [0xcc; 128 * 1024];
            assert_eq!(reader.read(&mut []).unwrap(), 0);
            loop {
                buffer.fill(0xcc);
                let count = reader.read(&mut buffer).unwrap();
                if count == 0 {
                    break;
                }
                assert!(count <= 64 * 1024);
                output.extend_from_slice(&buffer[..count]);
            }
            assert_eq!(reader.read(&mut buffer).unwrap(), 0);
            assert_eq!(output, fixture);
            assert_eq!(blake3::hash(&output), hash.finalize());
        }
    }

    #[test]
    fn reader_handles_partial_source_reads_across_padding_boundary() {
        let bytes = vec![0xab; 1025];
        let plan = FullTargetPlan::new(&mut Cursor::new(&bytes), 4096, 4096).unwrap();
        struct ShortReads<R>(R);
        impl<R: Read> Read for ShortReads<R> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let limit = buffer.len().min(7);
                self.0.read(&mut buffer[..limit])
            }
        }
        let mut reader = plan.reader(ShortReads(Cursor::new(bytes.clone())), || false);
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        let mut fixture = bytes;
        fixture.resize(4096, 0);
        assert_eq!(output, fixture);
        let mut hash = blake3::Hasher::new();
        hash.update(&fixture[..1025]);
        plan.hash_zero_fill(&mut hash, || false).unwrap();
        assert_eq!(blake3::hash(&output), hash.finalize());
    }

    #[test]
    fn reader_rejects_changed_lengths_before_returning_final_chunk() {
        for target in [512, 4096] {
            let mut source = Cursor::new(vec![0x5a; 512]);
            let plan = FullTargetPlan::new(&mut source, target, target as u32).unwrap();
            source.get_mut().truncate(511);
            let mut reader = plan.reader(source, || false);
            let mut buffer = [0; 512];
            assert_eq!(
                reader.read(&mut buffer).unwrap_err().kind(),
                ErrorKind::UnexpectedEof
            );
            assert!(reader.read(&mut buffer).is_err());

            let mut reader = plan.reader(Cursor::new([0x5a; 513]), || false);
            assert_eq!(
                reader.read(&mut buffer).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
            assert!(reader.read(&mut buffer).is_err());
        }
    }

    #[test]
    fn reader_cancels_during_zero_fill_on_a_large_target() {
        let bytes = hybrid();
        let plan = FullTargetPlan::new(&mut Cursor::new(&bytes), u64::MAX - 4095, 4096).unwrap();
        let cancel = std::cell::Cell::new(false);
        let mut reader = plan.reader(Cursor::new(&bytes), || cancel.get());
        let mut output = vec![0; bytes.len()];
        reader.read_exact(&mut output).unwrap();
        assert_eq!(output, bytes);
        let mut tail = [0xff; 64 * 1024];
        reader.read_exact(&mut tail).unwrap();
        assert_eq!(tail, [0; 64 * 1024]);
        cancel.set(true);
        assert_eq!(reader.read(&mut tail).unwrap_err().to_string(), "cancelled");
    }

    struct Target {
        device: Device,
        file: File,
    }

    impl Read for Target {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.file.read(buf)
        }
    }

    impl Write for Target {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.file.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }

    impl Seek for Target {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.file.seek(pos)
        }
    }

    impl RawDevice for Target {
        fn device(&self) -> &Device {
            &self.device
        }

        fn sync_all(&self) -> io::Result<()> {
            self.file.sync_all()
        }
    }

    const CAPACITY: usize = 4 * 1024 * 1024 + 4096;

    fn transfer(
        image: &[u8],
        capacity: usize,
        cancel: &AtomicBool,
        mut progress: impl FnMut(Progress, &mut File),
    ) -> (io::Result<u64>, Vec<u8>, blake3::Hash) {
        let mut target = Target {
            device: Device {
                id: "fixture".into(),
                label: "USB".into(),
                size_bytes: capacity as u64,
                removable: true,
                system: false,
                mounted: false,
                unavailable: None,
            },
            file: tempfile::tempfile().unwrap(),
        };
        target.file.write_all(&vec![0xa5; capacity]).unwrap();
        let mut source = Cursor::new(image);
        let plan = FullTargetPlan::new(&mut source, target.device.size_bytes, 4096).unwrap();
        let mut hash = blake3::Hasher::new();
        hash.update(image);
        plan.hash_zero_fill(&mut hash, || false).unwrap();
        let expected = hash.finalize();
        let mut fixture = target.file.try_clone().unwrap();
        let result = write_checked(
            plan.reader(source, || cancel.load(Ordering::Relaxed)),
            &mut target,
            Options {
                expected_bytes: Some(plan.target_bytes()),
                alignment: 4096,
                queue_depth: 1,
            },
            cancel,
            |event| progress(event, &mut fixture),
            expected,
        );
        target.file.rewind().unwrap();
        let mut bytes = Vec::new();
        target.file.read_to_end(&mut bytes).unwrap();
        (result, bytes, expected)
    }

    #[test]
    fn full_target_overwrites_and_verifies_every_byte() {
        let image = hybrid();
        for capacity in [image.len(), CAPACITY] {
            let mut totals = Vec::new();
            let (result, bytes, expected) =
                transfer(&image, capacity, &AtomicBool::new(false), |event, _| {
                    assert_eq!(event.total, Some(capacity as u64));
                    if event.bytes == capacity as u64 {
                        totals.push(event.phase);
                    }
                });
            assert_eq!(result.unwrap(), capacity as u64);
            assert_eq!(totals, [Phase::Writing, Phase::Verifying]);
            assert_eq!(bytes.len(), capacity);
            assert_eq!(&bytes[..image.len()], image);
            assert!(bytes[image.len()..].iter().all(|&byte| byte == 0));
            assert_eq!(blake3::hash(&bytes), expected);
        }
    }

    #[test]
    fn full_target_rejects_corruption_in_last_sector() {
        let (result, bytes, _) = transfer(
            &hybrid(),
            CAPACITY,
            &AtomicBool::new(false),
            |event, file| {
                if event.phase == Phase::Writing && event.bytes == CAPACITY as u64 {
                    file.seek(SeekFrom::End(-1)).unwrap();
                    file.write_all(&[1]).unwrap();
                }
            },
        );
        assert_eq!(bytes.last(), Some(&1));
        assert_eq!(result.unwrap_err().to_string(), "verification failed");
    }

    #[test]
    fn full_target_cancels_during_zero_fill() {
        let image = hybrid();
        let cancel = AtomicBool::new(false);
        let mut written = 0;
        let (result, bytes, _) = transfer(&image, CAPACITY, &cancel, |event, _| {
            assert_eq!(event.phase, Phase::Writing);
            written = event.bytes as usize;
            assert!(image.len() < written && written < CAPACITY);
            cancel.store(true, Ordering::Relaxed);
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
        assert!(bytes[image.len()..written].iter().all(|&byte| byte == 0));
        assert!(bytes[written..].iter().all(|&byte| byte == 0xa5));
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

    fn hybrid_with_spare_sector() -> Vec<u8> {
        let mut bytes = hybrid();
        bytes.extend([0; 4096]);
        bytes
    }

    #[test]
    fn unmarked_hybrid_can_grow() {
        let mut source = Cursor::new(hybrid_with_spare_sector());
        source.set_position(7);
        for alignment in [512, 4096] {
            let plan = FullTargetPlan::new(&mut source, 65536, alignment).unwrap();
            assert_eq!(plan.zero_fill_bytes(), 65536 - 45056);
            assert_eq!(source.position(), 7);
        }
    }

    fn assert_isolated_gpt_marker(offset: impl FnOnce(usize) -> usize) {
        let mut bytes = hybrid_with_spare_sector();
        let offset = offset(bytes.len());
        bytes[offset..offset + 8].copy_from_slice(b"EFI PART");
        let size = bytes.len() as u64;
        let mut source = Cursor::new(bytes);
        source.set_position(7);
        for alignment in [512, 4096] {
            let exact = FullTargetPlan::new(&mut source, size, alignment).unwrap();
            assert_eq!(exact.zero_fill_bytes(), 0);
            assert_eq!(source.position(), 7);
            let error = FullTargetPlan::new(&mut source, 65536, alignment).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput);
            assert_eq!(error.to_string(), "GPT requires an exact target size");
            assert_eq!(source.position(), 7);
        }
    }

    #[test]
    fn primary_4k_gpt_marker_alone_forbids_growth() {
        assert_isolated_gpt_marker(|_| 4096);
    }

    #[test]
    fn backup_4k_gpt_marker_alone_forbids_growth() {
        assert_isolated_gpt_marker(|size| size - 4096);
    }

    #[test]
    fn short_source_skips_incomplete_primary_4k_signature() {
        for size in [4095, 4097, 4103] {
            let mut bytes = vec![0; size];
            if size > 4096 {
                bytes[4096..].copy_from_slice(&b"EFI PART"[..size - 4096]);
            }
            let mut source = Cursor::new(bytes);
            source.set_position(7);
            let target = (size as u64).next_multiple_of(4096);
            let plan = FullTargetPlan::new(&mut source, target, 4096).unwrap();
            assert_eq!(plan.zero_fill_bytes(), target - size as u64);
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
