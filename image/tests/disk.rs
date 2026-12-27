#[path = "support/iso.rs"]
mod disc;
#[path = "support/wim.rs"]
mod fixture;

use flintusk_image::{
    DiskFormat, MediaObserver, MediaPhase, MediaProgress, WindowsOptions, create_windows_image,
    inspect_media_image, plan_media_image,
};
use std::io::{Cursor, ErrorKind, Read, Seek, SeekFrom, Write};

const CAP: u64 = 36 * 1024 * 1024;
const GPT: DiskFormat = DiskFormat::Gpt {
    disk_guid: [5; 16],
    partition_guid: [6; 16],
};

fn source() -> Cursor<Vec<u8>> {
    let mut iso = Cursor::new(disc::iso(&fixture::wim(&[(0, 20), (2, 10)]), false));
    iso.set_position(12);
    iso
}

fn at<const N: usize>(file: &mut std::fs::File, offset: u64) -> [u8; N] {
    let mut buffer = [0; N];
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.read_exact(&mut buffer).unwrap();
    buffer
}

#[test]
fn aligned_volume_and_partition_tables_with_both_gpt_copies() {
    for scheme in [DiskFormat::Volume, DiskFormat::Mbr, GPT] {
        let mut input = source();
        let mut file = tempfile::tempfile().unwrap();
        let options = WindowsOptions::new([7; 16]);
        let expected = plan_media_image(&mut input, CAP, scheme, options).unwrap();
        let result =
            create_windows_image(&mut input, &mut file, CAP, scheme, options, &mut ()).unwrap();
        assert_eq!(result, expected);
        assert_eq!(input.position(), 12);
        file.seek(SeekFrom::Start(43)).unwrap();
        let plan = inspect_media_image(&mut file).unwrap();
        assert_eq!(file.stream_position().unwrap(), 43);
        assert_eq!(plan, result.layout);
        let offset = if scheme == DiskFormat::Volume {
            0
        } else {
            1 << 20
        };
        let tail = if scheme == GPT { 33 * 512 } else { 0 };
        assert_eq!(plan.partition_offset, offset);
        assert_eq!(plan.partition_bytes, CAP - offset - tail);
        assert_eq!(at::<8>(&mut file, offset + 82), *b"FAT32   ");
        assert_eq!(
            at::<4>(&mut file, offset + 28),
            ((offset / 512) as u32).to_le_bytes()
        );
        if offset != 0 {
            assert_eq!(at::<512>(&mut file, offset - 512), [0; 512]);
            assert_eq!(at::<2>(&mut file, 510), [0x55, 0xaa]);
            assert_eq!(
                at::<1>(&mut file, 450),
                [if scheme == GPT { 0xee } else { 0x0c }]
            );
        }
        if scheme == GPT {
            let primary = at::<16384>(&mut file, 1024);
            assert_eq!(at::<16384>(&mut file, CAP - tail), primary);
            assert_eq!(primary[..4], [0x28, 0x73, 0x2a, 0xc1]);
            assert_eq!(primary[32..40], 2048u64.to_le_bytes());
            assert_eq!(primary[40..48], (CAP / 512 - 34).to_le_bytes());
            for header in [512, CAP - 512] {
                let mut bytes = at::<92>(&mut file, header);
                assert_eq!(&bytes[..8], b"EFI PART");
                assert_eq!(bytes[88..92], crc32fast::hash(&primary).to_le_bytes());
                let crc = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
                bytes[16..20].fill(0);
                assert_eq!(crc32fast::hash(&bytes), crc);
            }
            for offset in [CAP - 512 + 24, CAP - tail + 7, 512 + 16, 1024 + 8] {
                let [b] = at::<1>(&mut file, offset);
                file.seek(SeekFrom::Start(offset)).unwrap();
                file.write_all(&[b ^ 1]).unwrap();
                assert!(inspect_media_image(&mut file).is_err());
                assert_eq!(file.stream_position().unwrap(), offset + 1);
                file.seek(SeekFrom::Start(offset)).unwrap();
                file.write_all(&[b]).unwrap();
            }
        }
    }
}

#[test]
fn inspection_rejects_one_bad_mirror_and_matching_allocation_errors() {
    let mut file = tempfile::tempfile().unwrap();
    let plan = create_windows_image(
        &mut source(),
        &mut file,
        CAP,
        GPT,
        WindowsOptions::new([7; 16]),
        &mut (),
    )
    .unwrap();
    let offset = plan.layout.partition_offset;
    let first = offset + u64::from(u16::from_le_bytes(at(&mut file, offset + 14))) * 512;
    let stride = u64::from(u32::from_le_bytes(at(&mut file, offset + 36))) * 512;
    let free = u64::from(u32::from_le_bytes(at(&mut file, offset + 512 + 492)));
    for (cluster, replacement, copies) in
        [(2, 3u32, 1), (2, 0, 2), (3, 3, 2), (free, 0x0fff_ffff, 2)]
    {
        let pos = first + cluster * 4;
        let original = at::<4>(&mut file, pos);
        for value in [replacement.to_le_bytes(), original] {
            for copy in 0..copies {
                file.seek(SeekFrom::Start(pos + (1 - copy) * stride))
                    .unwrap();
                file.write_all(&value).unwrap();
            }
            file.seek(SeekFrom::Start(51)).unwrap();
            let result = inspect_media_image(&mut file);
            assert_eq!(file.stream_position().unwrap(), 51);
            if value == original {
                assert_eq!(result.unwrap(), plan.layout);
            } else {
                assert!(result.is_err());
            }
        }
    }
}

#[test]
fn insufficient_partition_and_invalid_iso_do_not_resize_anything() {
    let mut file = tempfile::tempfile().unwrap();
    let options = WindowsOptions::new([7; 16]);
    for (mut input, len) in [(source(), 66_581 * 512), (Cursor::new(vec![0; 512]), CAP)] {
        assert!(create_windows_image(&mut input, &mut file, len, GPT, options, &mut ()).is_err());
        assert_eq!(file.metadata().unwrap().len(), 0);
    }
    file.write_all(b"guard").unwrap();
    assert!(create_windows_image(&mut source(), &mut file, CAP, GPT, options, &mut ()).is_err());
    assert_eq!(&at::<5>(&mut file, 0), b"guard");
}

#[test]
fn cancellation_never_reports_a_completed_disk() {
    #[derive(Default)]
    struct Stop(Vec<MediaPhase>);
    impl MediaObserver for Stop {
        fn progress(&mut self, p: MediaProgress) {
            self.0.push(p.phase);
        }
        fn cancelled(&self) -> bool {
            self.0.last() == Some(&MediaPhase::Finalizing)
        }
    }
    let mut stop = Stop::default();
    let mut input = source();
    let mut file = tempfile::tempfile().unwrap();
    let error = create_windows_image(
        &mut input,
        &mut file,
        CAP,
        GPT,
        WindowsOptions::new([8; 16]),
        &mut stop,
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    assert!(!stop.0.contains(&MediaPhase::Published));
    assert_eq!(input.position(), 12);
}
