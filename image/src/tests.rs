use super::*;
use std::io::{Cursor, Write};
use zip::{ZipWriter, write::SimpleFileOptions};

const GZIP: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\x03K\xcb\xc9\xcc+)-\xce\x06\x00\xef\xc8\\^\x08\x00\x00\x00";

fn unpack(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(bytes)?;
    let mut result = Vec::new();
    open(file.path())?.read_to_end(&mut result)?;
    Ok(result)
}

fn archive(names: &[&str]) -> Vec<u8> {
    archive_with(names, SimpleFileOptions::default())
}

fn archive_with(names: &[&str], options: SimpleFileOptions) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for name in names {
        zip.start_file(*name, options).unwrap();
        zip.write_all(b"flintusk").unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[test]
fn rejects_extra_byte_inside_deflated_zip_entry() {
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut bytes = archive_with(&["disk.iso"], options);
    let end = bytes.len() - 22;
    let directory = u32::from_le_bytes(bytes[end + 16..end + 20].try_into().unwrap());
    let size = u32::from_le_bytes(bytes[18..22].try_into().unwrap());
    // Extend the compressed range in both headers and move the central directory.
    bytes[18..22].copy_from_slice(&(size + 1).to_le_bytes());
    let field = directory as usize + 20;
    bytes[field..field + 4].copy_from_slice(&(size + 1).to_le_bytes());
    bytes[end + 16..end + 20].copy_from_slice(&(directory + 1).to_le_bytes());
    bytes.insert(directory as usize, 0);
    assert_eq!(
        unpack(&bytes).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn reads_stored_and_deflated_zip_entries_one_byte_at_a_time() {
    for method in [
        zip::CompressionMethod::Stored,
        zip::CompressionMethod::Deflated,
    ] {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let bytes = archive_with(
            &["disk.iso"],
            SimpleFileOptions::default().compression_method(method),
        );
        file.write_all(&bytes).unwrap();
        let mut reader = open(file.path()).unwrap();
        let mut byte = [0];
        for expected in b"flintusk" {
            assert_eq!(reader.read(&mut []).unwrap(), 0);
            reader.read_exact(&mut byte).unwrap();
            assert_eq!(byte[0], *expected);
        }
        assert_eq!(reader.read(&mut byte).unwrap(), 0);
    }
}

#[test]
fn reads_raw_and_rejects_ambiguous_or_empty_input() {
    assert_eq!(unpack(b"raw").unwrap(), b"raw");
    assert!(unpack(b"").is_err());
    assert!(unpack(&archive(&["one", "two"])).is_err());
    assert!(unpack(&archive(&[])).is_err());
}

#[test]
fn rejects_damaged_second_gzip_trailer() {
    let members = GZIP.repeat(2);
    assert_eq!(unpack(&members).unwrap(), b"flintuskflintusk");

    let mut corrupt = members.clone();
    corrupt[members.len() - 8] ^= 1;
    assert!(unpack(&corrupt).is_err(), "second member CRC");
    assert!(
        unpack(&members[..members.len() - 1]).is_err(),
        "truncated second trailer"
    );
}

#[test]
fn detects_streams_and_rejects_damage() {
    let zip = archive(&["disk.iso"]);
    let cases: &[(&[u8], usize)] = &[
        (GZIP, 20),
        (b"\xfd7zXZ\x00\x00\x04\xe6\xd6\xb4F\x02\x00!\x01\x16\x00\x00\x00t/\xe5\xa3\x01\x00\x07flintusk\x00\xdb\xfaS_C[\xbe\xf9\x00\x01 \x08\xbb\x19\xd9\xbb\x1f\xb6\xf3}\x01\x00\x00\x00\x00\x04YZ", 28),
        (b"(\xb5/\xfd\x04XA\x00\x00flintuskG\xca\xb2h", 13),
        (b"BZh91AY&SYR\xc4^5\x00\x00\x00\x01\x80\x01-\x0e\x00 \x00!\x93#!\x0c\x08O\x9e\xd9|]\xc9\x14\xe1BAK\x11x\xd4", 10),
        (&zip, 39),
    ];
    for &(bytes, offset) in cases {
        assert_eq!(unpack(bytes).unwrap(), b"flintusk");
        if !bytes.starts_with(b"PK") {
            let mut joined = bytes.repeat(2);
            assert_eq!(unpack(&joined).unwrap(), b"flintuskflintusk");
            assert!(
                unpack(&joined[..joined.len() - 1]).is_err(),
                "truncated second member {:?}",
                &bytes[..4]
            );
            joined[bytes.len() + offset] ^= 1;
            assert!(
                unpack(&joined).is_err(),
                "bad second member {:?}",
                &bytes[..4]
            );
        }
        assert!(
            unpack(&bytes[..bytes.len() - 1]).is_err(),
            "truncated {:?}",
            &bytes[..4]
        );
        let mut corrupt = bytes.to_vec();
        corrupt[offset] ^= 1;
        assert!(unpack(&corrupt).is_err(), "corrupt {:?}", &bytes[..4]);
    }
}
