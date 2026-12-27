use super::*;
use std::{
    io::Cursor,
    sync::{Arc, Mutex},
};

fn disk() -> Disk {
    Disk {
        number: 7,
        serial: "AB123".into(),
        label: "USB A".into(),
        generation: Some(42),
        usb: true,
        removable: true,
        writable: true,
        capacity: 4096,
        logical: 512,
        physical: 4096,
        layout: Layout {
            protected: false,
            identity: [1; 16],
            partitions: vec![(0, 2048), (2048, 2048)],
        },
    }
}

fn snapshot() -> Snapshot {
    Snapshot {
        disks: vec![disk()],
        volumes: vec![
            Volume {
                name: "first".into(),
                extents: vec![(7, 0, 2048)],
                mounted: false,
                boot: false,
                pagefile: false,
            },
            Volume {
                name: "second".into(),
                extents: vec![(7, 2048, 2048)],
                mounted: false,
                boot: false,
                pagefile: false,
            },
        ],
    }
}

type Log = Arc<Mutex<Vec<&'static str>>>;

struct Resource(Log, &'static str);

impl Drop for Resource {
    fn drop(&mut self) {
        self.0.lock().unwrap().push(self.1);
    }
}

struct Memory(Cursor<Vec<u8>>, Resource);

impl Read for Memory {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.1.0.lock().unwrap().push("read");
        self.0.read(buf)
    }
}

impl Write for Memory {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.1.0.lock().unwrap().push("write");
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Memory {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

#[derive(Default)]
enum Fault {
    #[default]
    None,
    NoProof,
    SecondLock,
    CancelAfterFirstLock(Arc<AtomicBool>),
    Inaccessible,
    Unplug,
    SourceOnTarget,
}

struct Fake {
    current: Snapshot,
    opened: Disk,
    fault: Fault,
    log: Log,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            current: snapshot(),
            opened: disk(),
            fault: Fault::None,
            log: Log::default(),
        }
    }
}

impl Backend for Fake {
    type Lease = Resource;
    type Lock = Resource;
    type Handle = Memory;

    fn snapshot(&self) -> io::Result<Snapshot> {
        if matches!(self.fault, Fault::Inaccessible) {
            return Err(denied("cannot inspect volume extents"));
        }
        Ok(self.current.clone())
    }

    fn protect(&self, disk: &Disk, volumes: &[Volume]) -> io::Result<Self::Lease> {
        assert_eq!(disk.generation, Some(42));
        assert_eq!(volumes.len(), 2);
        if matches!(self.fault, Fault::NoProof) {
            return Err(no_proof());
        }
        Ok(Resource(self.log.clone(), "release"))
    }

    fn lock(&self, volume: &Volume) -> io::Result<Self::Lock> {
        let mut log = self.log.lock().unwrap();
        if volume.name == "first" {
            log.push("lock1");
            if let Fault::CancelAfterFirstLock(cancel) = &self.fault {
                cancel.store(true, Ordering::Release);
            }
            Ok(Resource(self.log.clone(), "close1"))
        } else {
            log.push("lock2");
            let handle = Resource(self.log.clone(), "close2");
            drop(log);
            if matches!(self.fault, Fault::SecondLock) {
                return Err(denied("volume busy"));
            }
            Ok(handle)
        }
    }

    fn open(&self, number: u32) -> io::Result<Self::Handle> {
        assert_eq!(number, 7);
        self.log.lock().unwrap().push("open");
        Ok(Memory(
            Cursor::new(vec![0; 4096]),
            Resource(self.log.clone(), "close"),
        ))
    }

    fn inspect(&self, _: &Self::Handle, _: u32) -> io::Result<Disk> {
        Ok(self.opened.clone())
    }

    fn source_disk(&self, _: &std::fs::File) -> io::Result<u32> {
        Ok(if matches!(self.fault, Fault::SourceOnTarget) {
            7
        } else {
            8
        })
    }

    fn sync(&self, _: &Self::Handle) -> io::Result<()> {
        self.log.lock().unwrap().push("sync");
        if matches!(self.fault, Fault::Unplug) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(())
    }
}

fn acquire(fake: Fake) -> io::Result<Guard<Fake>> {
    snapshot()
        .select(&disk().id())?
        .acquire(fake, "4096", "USB A", &AtomicBool::new(false))
}

fn refusal<T>(result: io::Result<T>) -> io::Error {
    match result {
        Err(e) => e,
        Ok(_) => panic!("unsafe target was accepted"),
    }
}

#[test]
fn w1_mounted_without_paths_and_denied_mount_probe_are_not_idle() {
    assert!(mount_state(&[0], 1, || Ok(true)).unwrap());
    assert!(mount_state(&[67, 58, 92, 0, 0], 5, || panic!()).unwrap());
    let error = refusal(mount_state(&[0], 1, || {
        Err(io::ErrorKind::PermissionDenied.into())
    }));
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("mount state"));
    refusal(mount_state(&[0], 2, || Ok(false)));
}

#[test]
fn w1_rejects_hidden_mount_boot_pagefile_and_unsafe_disk_properties() {
    for (case, reason) in [
        (0, "boot"),
        (1, "mounted"),
        (2, "multi-disk"),
        (3, "USB"),
        (4, "fixed"),
        (5, "pagefile"),
        (6, "recovery"),
        (7, "read-only"),
        (8, "partition"),
        (9, "extent"),
    ] {
        let mut inventory = snapshot();
        match case {
            0 => inventory.volumes[1].boot = true,
            1 => inventory.volumes[1].mounted = true,
            2 => inventory.volumes[0].extents.push((8, 0, 512)),
            3 => inventory.disks[0].usb = false,
            4 => inventory.disks[0].removable = false,
            5 => inventory.volumes[1].pagefile = true,
            6 => inventory.disks[0].layout.protected = true,
            7 => inventory.disks[0].writable = false,
            8 => inventory.volumes.clear(),
            _ => inventory.volumes[0].extents[0].2 = u64::MAX,
        }
        let error = refusal(inventory.select(&disk().id()));
        assert!(error.to_string().contains(reason), "{case}: {error}");
    }
}

#[test]
fn w1_unknown_evidence_never_requests_write_access() {
    for fault in [Fault::Inaccessible, Fault::NoProof] {
        let fake = Fake {
            fault,
            ..Fake::default()
        };
        let log = fake.log.clone();
        let error = refusal(acquire(fake));
        assert!(matches!(
            error.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
        ));
        assert!(log.lock().unwrap().is_empty());
    }
    let mut fake = Fake::default();
    fake.current.disks[0].generation = None;
    let log = fake.log.clone();
    let target = fake
        .current
        .clone()
        .select(&fake.current.disks[0].id())
        .unwrap();
    let error = refusal(target.acquire(fake, "4096", "USB A", &AtomicBool::new(false)));
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(log.lock().unwrap().is_empty());
}

#[test]
fn w2_rejects_same_number_replacement_during_volume_discovery() {
    let mut changed = disk();
    changed.generation = Some(43);
    assert_ne!(changed.id(), disk().id());
    let mut observations = [vec![disk()], vec![changed]].into_iter();
    let mixed = Snapshot::discover(
        || Ok(observations.next().unwrap()),
        || Ok(snapshot().volumes),
    );
    assert_eq!(refusal(mixed).kind(), io::ErrorKind::InvalidData);
}

#[test]
fn w2_stale_selection_cancellation_and_mismatch_never_lock() {
    for case in 0..7 {
        let mut fake = Fake::default();
        let log = fake.log.clone();
        match case {
            0 => fake.current.disks[0].serial = "OTHER".into(),
            1 => fake.current.disks[0].generation = Some(43),
            2 => fake.current.disks[0].physical = 512,
            3 => fake.current.volumes[0].mounted = true,
            4 => fake.current.disks[0].layout.identity[0] = 8,
            _ => (),
        }
        let target = snapshot().select(&disk().id()).unwrap();
        let size = if case == 5 { "04096" } else { "4096" };
        refusal(target.acquire(fake, size, "USB A", &AtomicBool::new(case == 6)));
        assert!(log.lock().unwrap().is_empty());
    }
}

#[test]
fn w2_failed_second_lock_closes_both_handles_without_opening_disk() {
    let fake = Fake {
        fault: Fault::SecondLock,
        ..Fake::default()
    };
    let log = fake.log.clone();
    assert_eq!(
        refusal(acquire(fake)).kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        *log.lock().unwrap(),
        ["lock1", "lock2", "close2", "close1", "release"]
    );
}

#[test]
fn w2_cancellation_after_first_lock_releases_without_next_request() {
    let cancel = Arc::new(AtomicBool::new(false));
    let fake = Fake {
        fault: Fault::CancelAfterFirstLock(cancel.clone()),
        ..Fake::default()
    };
    let log = fake.log.clone();
    let target = snapshot().select(&disk().id()).unwrap();
    let error = refusal(target.acquire(fake, "4096", "USB A", &cancel));
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(*log.lock().unwrap(), ["lock1", "close1", "release"]);
}

#[test]
fn w2_reused_opened_number_or_changed_geometry_closes_without_writing() {
    for case in 0..3 {
        let mut fake = Fake::default();
        let log = fake.log.clone();
        match case {
            0 => fake.opened.serial = "OTHER".into(),
            1 => fake.opened.generation = None,
            _ => fake.opened.physical = 512,
        }
        refusal(acquire(fake));
        assert_eq!(
            *log.lock().unwrap(),
            [
                "lock1", "lock2", "open", "close", "close2", "close1", "release"
            ]
        );
    }
}

#[repr(align(4096))]
struct Sector([u8; 4096]);

#[test]
fn w2_unplug_during_flush_cannot_verify_and_releases_locks() {
    let fake = Fake {
        fault: Fault::Unplug,
        ..Fake::default()
    };
    let log = fake.log.clone();
    let mut guard = acquire(fake).unwrap();
    guard.write_all(&Sector([1; 4096]).0).unwrap();
    assert_eq!(
        refusal(guard.sync_all()).kind(),
        io::ErrorKind::NotConnected
    );
    drop(guard);
    assert_eq!(
        *log.lock().unwrap(),
        [
            "lock1", "lock2", "open", "write", "sync", "close", "close2", "close1", "release"
        ]
    );
}

#[test]
fn w2_invalid_geometry_alignment_and_out_of_bounds_io_are_rejected() {
    for (logical, physical) in [(0, 4096), (512, 768), (4096, 512), (512, 8192)] {
        let mut inventory = snapshot();
        inventory.disks[0].logical = logical;
        inventory.disks[0].physical = physical;
        let id = inventory.disks[0].id();
        refusal(inventory.select(&id));
    }
    let mut guard = acquire(Fake::default()).unwrap();
    let bytes = Sector([3; 4096]);
    refusal(guard.seek(SeekFrom::End(i64::MAX)));
    refusal(guard.seek(SeekFrom::Current(-1)));
    refusal(guard.seek(SeekFrom::Start(1)));
    refusal(guard.write(&bytes.0[..512]));
    guard.seek(SeekFrom::End(0)).unwrap();
    refusal(guard.write(&bytes.0));
}

#[test]
fn w3_guarded_512e_transfer_holds_locks_until_verified() -> io::Result<()> {
    let fake = Fake::default();
    let log = fake.log.clone();
    let mut guard = acquire(fake)?;
    assert_eq!(guard.sector_sizes()?, (512, 4096));
    let source = Sector([0x5a; 4096]);
    let mut result = Sector([0; 4096]);
    guard.write_all(&source.0)?;
    guard.sync_all()?;
    guard.rewind()?;
    guard.read_exact(&mut result.0)?;
    assert_eq!(source.0, result.0);
    drop(guard);
    assert_eq!(
        *log.lock().unwrap(),
        [
            "lock1", "lock2", "open", "write", "sync", "read", "close", "close2", "close1",
            "release"
        ]
    );
    Ok(())
}

#[test]
fn w2_source_on_target_never_writes() -> io::Result<()> {
    let fake = Fake {
        fault: Fault::SourceOnTarget,
        ..Fake::default()
    };
    let log = fake.log.clone();
    let guard = acquire(fake)?;
    let source = tempfile::tempfile()?;
    assert_eq!(
        guard.check_source(&source).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    drop(guard);
    assert!(!log.lock().unwrap().contains(&"write"));
    Ok(())
}

#[test]
fn w3_guarded_writer() -> io::Result<()> {
    crate::verify_fixture(&mut acquire(Fake::default())?)
}
