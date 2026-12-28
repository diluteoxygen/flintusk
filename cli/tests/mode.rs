use std::fs;
use std::process::Command;

#[path = "../../image/tests/support/iso.rs"]
mod disc;
#[path = "../../image/tests/support/wim.rs"]
mod fixture;

fn check_mode(bytes: &[u8], expected: Result<&str, &str>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source file.iso");
    fs::write(&path, bytes).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_flintusk"))
        .arg("mode")
        .arg(&path)
        .output()
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    match expected {
        Ok(mode) => {
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, format!("{mode}\n").as_bytes());
            assert!(output.stderr.is_empty());
        }
        Err(reason) => {
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            let message = String::from_utf8(output.stderr).unwrap();
            assert!(message.contains(reason), "{message:?}");
        }
    }
}

#[test]
fn distinguishes_partitioned_images_from_plain_installers() {
    let mut bytes = disc::iso(&fixture::wim(&[(2, 10), (0, 2400)]), true);
    // A boot signature without a partition does not make an ISO hybrid.
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    check_mode(&bytes, Ok("plain\twindows-extract"));
    bytes[450] = 0x17;
    let sectors = (bytes.len() / 512) as u32;
    bytes[458..462].copy_from_slice(&sectors.to_le_bytes());
    check_mode(&bytes, Ok("hybrid\traw-copy"));

    disc::add(&mut bytes, 18, b"DATA.BIN;1", 30, 2048, 128);
    disc::add(&mut bytes, 18, b"DATA.BIN;1", 32, 2048, 0);
    check_mode(&bytes, Ok("hybrid\traw-copy"));

    let mut interleaved = bytes.clone();
    disc::add(&mut interleaved, 18, b"GAPPED.BIN;1", 45, 4096, 0);
    let name = interleaved
        .windows(12)
        .position(|w| w == b"GAPPED.BIN;1")
        .unwrap();
    interleaved[name - 7..name - 5].copy_from_slice(&[1, 1]);
    check_mode(&interleaved, Ok("hybrid\traw-copy"));
    interleaved[name - 6] = 2;
    check_mode(&interleaved, Err("ISO extent exceeds volume"));

    let mut broken = bytes.clone();
    broken[18 * 2048] = 1;
    check_mode(&broken, Err("invalid ISO directory record length"));
    let mut unfinished = bytes.clone();
    disc::add(&mut unfinished, 18, b"MORE.BIN;1", 34, 2048, 128);
    check_mode(&unfinished, Err("incomplete ISO file section chain"));

    let mut mismatched = bytes.clone();
    disc::add(&mut mismatched, 18, b"OTHER.BIN;1", 34, 2048, 128);
    disc::add(&mut mismatched, 18, b"OTHER.BIN;1", 36, 2048, 4);
    check_mode(&mismatched, Err("incomplete ISO file section chain"));

    bytes[454..458].copy_from_slice(&u32::MAX.to_le_bytes());
    check_mode(&bytes, Err("MBR partition exceeds image size"));
}

#[test]
fn rejects_non_iso_missing_installer_and_bad_root_extent() {
    check_mode(b"plain text", Err("expected an ISO9660 image"));
    let mut bytes = disc::iso(&fixture::wim(&[(2, 10)]), false);
    bytes[19 * 2048..20 * 2048].fill(0);
    check_mode(&bytes, Err("missing ISO SOURCES/INSTALL.WIM"));

    let offset = 16 * 2048 + 156 + 2;
    bytes[offset..offset + 8].fill(0xff);
    check_mode(&bytes, Err("ISO extent exceeds volume"));
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    bytes[450] = 0x17;
    bytes[458] = 1;
    check_mode(&bytes, Err("ISO extent exceeds volume"));
}

#[test]
fn hybrid_root_references_must_be_directories_pointing_to_the_root() {
    let mut bytes = disc::iso(&fixture::wim(&[(2, 10)]), false);
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    bytes[450] = 0x17;
    bytes[458] = 1;
    let root = 18 * 2048;
    bytes[root..root + 2048].fill(0);
    disc::add(&mut bytes, 18, &[0], 18, 2048, 2);
    disc::add(&mut bytes, 18, &[1], 18, 2048, 2);
    check_mode(&bytes, Ok("hybrid\traw-copy"));
    for start in [root, root + 34] {
        let mut damaged = bytes.clone();
        damaged[start + 25..start + 28].copy_from_slice(&[0, 1, 1]);
        check_mode(&damaged, Err("invalid ISO root reference"));
        let mut misplaced = bytes.clone();
        misplaced[start + 2..start + 6].copy_from_slice(&19u32.to_le_bytes());
        misplaced[start + 6..start + 10].copy_from_slice(&19u32.to_be_bytes());
        check_mode(&misplaced, Err("directory reference"));
    }
}
