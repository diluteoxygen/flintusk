use flintusk_image::build_gpt;
use std::io::ErrorKind;

#[test]
fn gpt_rejects_one_sector_below_minimum() {
    let error = build_gpt(2_081 * 512, [1; 16], [2; 16]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
}

#[test]
fn minimum_gpt_fits_one_partition_sector_before_backup_metadata() {
    let layout = build_gpt(2_082 * 512, [1; 16], [2; 16]).unwrap();
    let entries = layout.partition_array;
    assert_eq!(&entries[16..32], &[2; 16]);
    assert_eq!(&entries[32..40], &2048u64.to_le_bytes());
    assert_eq!(&entries[40..48], &2048u64.to_le_bytes());
    assert_eq!(layout.backup_array_lba, 2049);

    for (mut header, current, alternate, array) in [
        (layout.primary_header, 1u64, 2081u64, 2u64),
        (layout.backup_header, 2081, 1, 2049),
    ] {
        assert_eq!(&header[..8], b"EFI PART");
        assert_eq!(&header[12..16], &92u32.to_le_bytes());
        assert_eq!(&header[24..32], &current.to_le_bytes());
        assert_eq!(&header[32..40], &alternate.to_le_bytes());
        assert_eq!(&header[48..56], &2048u64.to_le_bytes());
        assert_eq!(&header[72..80], &array.to_le_bytes());
        let checksum = u32::from_le_bytes(header[16..20].try_into().unwrap());
        header[16..20].fill(0);
        assert_eq!(checksum, crc32fast::hash(&header[..92]));
    }
}
