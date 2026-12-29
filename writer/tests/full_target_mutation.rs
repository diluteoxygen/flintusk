// Exercise the crate-private checked entry point without exposing it publicly.
#[path = "../src/pipeline.rs"]
pub mod pipeline;

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;

use flintusk_core::Device;
use flintusk_platform::RawDevice;
use flintusk_writer::FullTargetPlan;
use pipeline::{Options, Phase, write_checked};

const CAPACITY: usize = 112 * 1024;
const IMAGE_BYTES: usize = 20 * 2048;

fn hybrid() -> Vec<u8> {
    let mut bytes = vec![0; IMAGE_BYTES];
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
    *bytes.last_mut().unwrap() = 0xa5;
    bytes
}

struct Target {
    file: File,
    device: Device,
    flushes: usize,
    syncs: Cell<usize>,
    read_bytes: usize,
}

impl Target {
    fn new() -> Self {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&vec![0xff; CAPACITY]).unwrap();
        Self {
            file,
            device: Device {
                id: "fixture".into(),
                label: "TEST".into(),
                size_bytes: CAPACITY as u64,
                removable: true,
                system: false,
                mounted: false,
                unavailable: None,
            },
            flushes: 0,
            syncs: Cell::new(0),
            read_bytes: 0,
        }
    }

    fn contents(&mut self) -> Vec<u8> {
        self.file.rewind().unwrap();
        let mut bytes = Vec::new();
        self.file.read_to_end(&mut bytes).unwrap();
        bytes
    }
}

impl Write for Target {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        self.file.flush()
    }
}

impl Read for Target {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.file.read(bytes)?;
        self.read_bytes += count;
        Ok(count)
    }
}

impl Seek for Target {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

impl RawDevice for Target {
    fn device(&self) -> &Device {
        &self.device
    }

    fn sync_all(&self) -> io::Result<()> {
        self.syncs.set(self.syncs.get() + 1);
        self.file.sync_all()
    }
}

#[test]
fn cancelling_final_zero_fill_chunk_preserves_source_hash_for_retry() {
    let mut image = hybrid();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&image).unwrap();
    file.rewind().unwrap();

    let plan = FullTargetPlan::new(&mut file, CAPACITY as u64, 4096).unwrap();
    assert_eq!(plan.zero_fill_bytes(), 72 * 1024);
    let mut hash = blake3::Hasher::new();
    io::copy(&mut file, &mut hash).unwrap();
    let source_digest = blake3::hash(&image);
    assert_eq!(hash.finalize(), source_digest);

    let mut checks = 0;
    let error = plan
        .hash_zero_fill(&mut hash, || {
            checks += 1;
            checks == 2
        })
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(checks, 2);
    assert_eq!(hash.finalize(), source_digest);

    plan.hash_zero_fill(&mut hash, || false).unwrap();
    image.resize(CAPACITY, 0);
    assert_eq!(hash.finalize(), blake3::hash(&image));
}

#[test]
fn same_length_mutation_changes_full_target_digest_with_intact_padding() {
    let mut image = hybrid();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&image).unwrap();
    file.rewind().unwrap();

    let plan = FullTargetPlan::new(&mut file, CAPACITY as u64, 4096).unwrap();
    assert_eq!(plan.zero_fill_bytes(), 72 * 1024);
    let mut hash = blake3::Hasher::new();
    io::copy(&mut file, &mut hash).unwrap();
    plan.hash_zero_fill(&mut hash, || false).unwrap();
    let preflight = hash.finalize();

    file.rewind().unwrap();
    let mut control = Vec::new();
    plan.reader(&mut file, || false)
        .read_to_end(&mut control)
        .unwrap();
    assert_eq!(control.len(), CAPACITY);
    assert_eq!(control[..IMAGE_BYTES], image);
    assert!(control[IMAGE_BYTES..].iter().all(|&byte| byte == 0));
    assert_eq!(blake3::hash(&control), preflight);

    file.seek(SeekFrom::End(-1)).unwrap();
    file.write_all(&[0x5a]).unwrap();
    assert_eq!(file.metadata().unwrap().len(), IMAGE_BYTES as u64);
    file.rewind().unwrap();

    let mut changed = Vec::new();
    plan.reader(&mut file, || false)
        .read_to_end(&mut changed)
        .unwrap();
    assert_eq!(changed.len(), CAPACITY);
    *image.last_mut().unwrap() = 0x5a;
    assert_eq!(changed[..IMAGE_BYTES], image);
    assert_eq!(changed[IMAGE_BYTES..], control[IMAGE_BYTES..]);
    assert_ne!(blake3::hash(&changed), preflight);

    let mut target = Target::new();
    let cancel = AtomicBool::new(false);
    let options = Options {
        expected_bytes: Some(plan.target_bytes()),
        alignment: 4096,
        ..Options::default()
    };
    file.rewind().unwrap();
    let error = write_checked(
        plan.reader(&mut file, || false),
        &mut target,
        options,
        &cancel,
        |event| assert_eq!(event.phase, Phase::Writing),
        preflight,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), "source changed since preflight");
    assert_eq!(target.flushes, 0);
    assert_eq!(target.syncs.get(), 0);
    assert_eq!(target.read_bytes, 0);
    assert_eq!(target.contents(), changed);

    file.seek(SeekFrom::End(-1)).unwrap();
    file.write_all(&control[IMAGE_BYTES - 1..IMAGE_BYTES])
        .unwrap();
    file.rewind().unwrap();
    let mut verified = 0;
    let written = write_checked(
        plan.reader(&mut file, || false),
        &mut target,
        options,
        &cancel,
        |event| {
            if event.phase == Phase::Verifying {
                verified = event.bytes;
            }
        },
        preflight,
    )
    .unwrap();
    assert_eq!(written, plan.target_bytes());
    assert_eq!(target.flushes, 1);
    assert_eq!(target.syncs.get(), 1);
    assert_eq!(target.read_bytes, CAPACITY);
    assert_eq!(verified, plan.target_bytes());
    assert_eq!(target.contents(), control);
}
