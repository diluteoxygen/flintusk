pub(super) use guarded::World;
use std::io;

const DISK: u64 = 2064;
const CHILD: u64 = 2065;

mod replies {
    use super::super::{decode_open_reply, tests::target};
    use std::{
        fs::File,
        io::{self, Read, Seek, Write},
    };
    use zbus::{Message, message::Builder, zvariant::Fd};

    fn reply() -> Builder<'static> {
        let request = Message::method_call("/block", "OpenDevice")
            .unwrap()
            .build(&())
            .unwrap();
        Message::method_return(&request.header()).unwrap()
    }

    fn file_reply() -> io::Result<(Message, File)> {
        let mut fixture = tempfile::NamedTempFile::new()?;
        fixture.write_all(b"fixture")?;
        fixture.rewind()?;
        // Track the lifetime of this open file description across fd duplication.
        fixture.as_file().lock()?;
        let observer = fixture.reopen()?;
        let message = reply().build(&Fd::from(fixture.as_file())).unwrap();
        Ok((message, observer))
    }

    #[test]
    fn decoded_file_outlives_reply_and_owns_the_descriptor() -> io::Result<()> {
        let (message, observer) = file_reply()?;
        let mut file = decode_open_reply(message)?;
        assert!(matches!(
            observer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)?;
        assert_eq!(contents, b"fixture");
        drop(file);
        observer.try_lock()?;
        Ok(())
    }

    #[test]
    fn missing_or_malformed_descriptors_are_errors() {
        let fixture = tempfile::NamedTempFile::new().unwrap();
        fixture.as_file().lock().unwrap();
        let observer = fixture.reopen().unwrap();
        let fd = Fd::from(fixture.as_file());
        let owned = std::os::fd::OwnedFd::from(fixture.as_file().try_clone().unwrap());
        for message in [
            reply().build(&()).unwrap(),
            reply().build(&0u32).unwrap(),
            reply().build(&(&fd, &fd)).unwrap(),
            // SAFETY: the body encodes a single zero index in either byte order.
            // Deliberately omit the referenced descriptor.
            unsafe { reply().build_raw_body(&[0; 4], "h", vec![]) }.unwrap(),
            // SAFETY: the body has the correct width for an fd index, but
            // the index is out of bounds in either byte order.
            unsafe { reply().build_raw_body(&[1; 4], "h", vec![owned.into()]) }.unwrap(),
        ] {
            assert!(decode_open_reply(message).is_err());
        }
        drop(fixture);
        observer.try_lock().unwrap();
    }

    fn assert_invalid_fd_reply(body: &[u8], count: usize) -> io::Result<()> {
        let mut observers = Vec::new();
        let mut descriptors = Vec::new();
        for _ in 0..count {
            let fixture = tempfile::NamedTempFile::new()?;
            fixture.as_file().lock()?;
            observers.push(fixture.reopen()?);
            descriptors.push(std::os::fd::OwnedFd::from(fixture.into_file()).into());
        }
        // SAFETY: both fixtures start with a complete zero index in either
        // byte order, and descriptor zero is present. Only the trailing bytes
        // or the extra descriptor violate the expected reply shape.
        let message = unsafe { reply().build_raw_body(body, "h", descriptors) }.unwrap();
        assert_eq!(
            decode_open_reply(message).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        for observer in observers {
            observer.try_lock()?;
        }
        Ok(())
    }

    #[test]
    fn rejects_trailing_bytes_after_fd_index() -> io::Result<()> {
        assert_invalid_fd_reply(&[0; 8], 1)
    }

    #[test]
    fn rejects_extra_descriptor_after_fd_index() -> io::Result<()> {
        assert_invalid_fd_reply(&[0; 4], 2)
    }

    #[test]
    fn rejected_regular_file_closes_without_writes() -> io::Result<()> {
        let (message, mut observer) = file_reply()?;
        let file = decode_open_reply(message)?;
        assert_eq!(
            target().validate_descriptor(&file).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        drop(file);
        observer.try_lock()?;
        let mut contents = Vec::new();
        observer.read_to_end(&mut contents)?;
        assert_eq!(contents, b"fixture");
        Ok(())
    }
}

#[test]
fn desktop_generation_survives_topology_validation_but_not_replacement() -> io::Result<()> {
    use super::{BLOCK, DRIVE, LinuxDevices, ManagedObjects, ObjectPath, Value};
    use crate::linux::Properties;
    use std::fs;
    use zbus::zvariant::{OwnedValue, Str};

    let root = tempfile::tempdir()?;
    let sys = root.path().join("sys");
    let proc = root.path().join("proc");
    let disk = sys.join("class/block/sdb");
    fs::create_dir_all(disk.join("queue"))?;
    fs::create_dir(disk.join("holders"))?;
    for (path, value) in [
        ("size", "8"),
        ("dev", "8:16"),
        ("diskseq", "42"),
        ("removable", "1"),
        ("queue/logical_block_size", "512"),
        ("queue/physical_block_size", "4096"),
    ] {
        fs::write(disk.join(path), value)?;
    }
    fs::create_dir_all(proc.join("self"))?;
    fs::write(
        proc.join("self/mountinfo"),
        "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n",
    )?;
    fs::write(proc.join("swaps"), "Filename Type Size Used Priority\n")?;
    let fixture = || {
        let mut objects = ManagedObjects::new();
        let drive = ObjectPath::try_from("/drive").unwrap();
        objects.entry(drive.clone().into()).or_default().insert(
            DRIVE.try_into().unwrap(),
            Properties::from([
                ("Removable".into(), true.into()),
                ("Model".into(), Str::from("Flash").into()),
                ("ConnectionBus".into(), Str::from("usb").into()),
            ]),
        );
        objects
            .entry("/block".try_into().unwrap())
            .or_default()
            .insert(
                BLOCK.try_into().unwrap(),
                Properties::from([
                    (
                        "Device".into(),
                        OwnedValue::try_from(Value::from(b"/dev/sdb\0".to_vec())).unwrap(),
                    ),
                    ("DeviceNumber".into(), DISK.into()),
                    ("Drive".into(), drive.into()),
                    ("HintSystem".into(), false.into()),
                    ("ReadOnly".into(), false.into()),
                    ("HintIgnore".into(), false.into()),
                    ("Size".into(), 4096u64.into()),
                    ("IdLabel".into(), Str::from("Rescue").into()),
                ]),
            );
        Ok(objects)
    };
    let select = |id| LinuxDevices::select_with(id, &sys, &proc, fixture);
    let id = "/dev/sdb@42";
    let selected = select(id)?;
    assert_eq!(selected.device().id, id);
    selected.revalidate(&select(id)?)?;
    fs::write(disk.join("diskseq"), "43")?;
    assert_eq!(select(id).err().unwrap().kind(), io::ErrorKind::InvalidData);
    assert_eq!(select("/dev/sdb")?.device().id, "/dev/sdb");
    Ok(())
}

#[test]
fn idle_disk_with_existing_whole_or_partition_writer_is_busy() {
    for number in [DISK, CHILD] {
        let world = World::default();
        // An ordinary open via any alias is keyed by dev_t, not by its pathname.
        assert!(world.start_writer(number));
        let result = world.acquire(|_| {});
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::ResourceBusy);
        world.assert_closed(0, 0, 0);
    }
}

#[test]
fn writer_arriving_during_authorization_prevents_first_byte() {
    for number in [DISK, CHILD] {
        let world = World::default();
        let result = world.acquire(|world| assert!(world.start_writer(number)));
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::ResourceBusy);
        world.assert_closed(1, 0, 0);
    }
}

mod guarded {
    use super::super::*;
    use super::super::{evidence::Access, tests::target};
    use super::{CHILD, DISK};
    use flintusk_core::AccessError;
    use std::{
        io::Cursor,
        sync::{Arc, Mutex},
    };

    #[derive(Default)]
    struct State {
        writer: Option<u64>,
        protected: Vec<u64>,
        inaccessible: bool,
        disconnected: bool,
        source_on_target: bool,
        opened: usize,
        closed: usize,
        claims: usize,
        releases: usize,
        writes: usize,
        synced: bool,
    }

    #[derive(Clone, Default)]
    pub(in crate::linux::open) struct World(Arc<Mutex<State>>);

    pub(in crate::linux::open) struct Handle {
        world: World,
        bytes: Cursor<Vec<u8>>,
        alter: Option<fn(&mut Metadata)>,
    }

    pub(in crate::linux::open) struct Guard(World);

    impl Drop for Guard {
        fn drop(&mut self) {
            let Guard(world) = self;
            let mut state = world.0.lock().unwrap();
            assert_eq!(state.opened, state.closed, "guard released before fd");
            state.protected.clear();
            state.releases += 1;
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            self.world.0.lock().unwrap().closed += 1;
        }
    }

    impl Descriptor for Handle {
        fn describe(&self) -> io::Result<Metadata> {
            let mut meta = Metadata {
                block: true,
                number: DISK,
                mode: libc::O_RDWR,
                flags: libc::FD_CLOEXEC,
                size: 4096,
                sectors: (512, 4096),
            };
            if let Some(alter) = self.alter {
                alter(&mut meta);
            }
            Ok(meta)
        }

        fn generation(&self) -> io::Result<u64> {
            Ok(if self.world.0.lock().unwrap().disconnected {
                43
            } else {
                42
            })
        }

        fn source_generation(&self, _: &File) -> io::Result<u64> {
            Ok(if self.world.0.lock().unwrap().source_on_target {
                42
            } else {
                7
            })
        }

        fn sync(&self) -> io::Result<()> {
            let mut state = self.world.0.lock().unwrap();
            assert_eq!(state.protected, [DISK, CHILD]);
            state.synced = true;
            Ok(())
        }
    }

    impl Read for Handle {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let state = self.world.0.lock().unwrap();
            assert_eq!(state.protected, [DISK, CHILD]);
            assert!(state.synced);
            self.bytes.read(bytes)
        }
    }

    impl Write for Handle {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut state = self.world.0.lock().unwrap();
            assert_eq!(state.protected, [DISK, CHILD]);
            state.writes += 1;
            state.synced = false;
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.bytes.flush()
        }
    }

    impl Seek for Handle {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.bytes.seek(pos)
        }
    }

    fn valid_request(request: &OpenRequest<'_>) -> bool {
        request.destination == "org.freedesktop.UDisks2"
            && request.path == "/block"
            && request.interface == "org.freedesktop.UDisks2.Block"
            && request.method == "OpenDevice"
            && request.mode == "rw"
            && request.options.len() == 1
            && matches!(request.options.get("flags"), Some(Value::I32(flags))
                if *flags == (libc::O_EXCL | libc::O_CLOEXEC))
    }

    impl World {
        pub(super) fn start_writer(&self, number: u64) -> bool {
            let mut state = self.0.lock().unwrap();
            if state.protected.contains(&number) {
                return false;
            }
            state.writer = Some(number);
            true
        }

        pub(in crate::linux::open) fn open(&self, request: OpenRequest<'_>) -> io::Result<Handle> {
            assert!(valid_request(&request));
            self.0.lock().unwrap().opened += 1;
            Ok(Handle {
                world: self.clone(),
                bytes: Cursor::new(vec![0xa5; 4096]),
                alter: None,
            })
        }

        pub(super) fn acquire(
            &self,
            during: impl FnOnce(&Self),
        ) -> io::Result<UsbDisk<Handle, Guard>> {
            target().acquire(
                "4096",
                "Rescue",
                &AtomicBool::new(false),
                |_| Ok(target()),
                self,
                |request| {
                    during(self);
                    self.open(request)
                },
            )
        }

        pub(in crate::linux::open) fn assert_closed(
            &self,
            opens: usize,
            claims: usize,
            writes: usize,
        ) {
            let state = self.0.lock().unwrap();
            assert_eq!((state.opened, state.closed), (opens, opens));
            assert_eq!((state.claims, state.releases), (claims, claims));
            assert_eq!(state.writes, writes);
            assert!(state.protected.is_empty());
        }
    }

    fn members(target: &UsbTarget) -> Vec<u64> {
        std::iter::once(target.identity.number)
            .chain(target.topology.partitions.iter().map(|part| part.number))
            .collect()
    }

    impl State {
        fn access(&self, members: &[u64]) -> io::Result<Access> {
            if self.inaccessible {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if self.writer.is_some_and(|n| members.contains(&n)) || !self.protected.is_empty() {
                return Ok(Access::Busy);
            }
            Ok(Access::Idle)
        }
    }

    impl Exclusion<Handle> for World {
        type Guard = Guard;

        fn probe(&self, target: &UsbTarget) -> io::Result<Access> {
            self.0.lock().unwrap().access(&members(target))
        }

        fn claim(&self, target: &UsbTarget, own: &Handle) -> io::Result<Guard> {
            assert!(Arc::ptr_eq(&self.0, &own.world.0));
            let mut state = self.0.lock().unwrap();
            let scope = members(target);
            // start_writer takes this same lock, closing the check-to-claim gap.
            state.access(&scope)?.require_idle()?;
            state.protected = scope;
            state.claims += 1;
            Ok(Guard(self.clone()))
        }
    }

    #[test]
    fn linux_unknown_exclusion_refuses_before_udisks_write_request() {
        let result = target().acquire(
            "4096",
            "Rescue",
            &AtomicBool::new(false),
            |_| Ok(target()),
            &LinuxExclusion,
            |_| -> io::Result<File> { panic!("requested write access") },
        );
        let err = result.err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(err.to_string().contains("all partitions"));
    }

    #[test]
    fn authorization_denial_is_not_retried() {
        let world = World::default();
        let mut requests = 0;
        let result = target().acquire(
            "4096",
            "Rescue",
            &AtomicBool::new(false),
            |_| Ok(target()),
            &world,
            |request| {
                assert!(valid_request(&request));
                requests += 1;
                Err::<Handle, _>(io::ErrorKind::PermissionDenied.into())
            },
        );
        assert_eq!(
            result.err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(requests, 1);
        world.assert_closed(0, 0, 0);
    }

    #[test]
    fn permission_loss_is_not_idle_before_or_during_authorization() {
        for during in [false, true] {
            let world = World::default();
            world.0.lock().unwrap().inaccessible = !during;
            let result = world.acquire(|world| world.0.lock().unwrap().inaccessible = true);
            assert_eq!(
                result.err().unwrap().kind(),
                io::ErrorKind::PermissionDenied
            );
            world.assert_closed(usize::from(during), 0, 0);
        }
    }

    #[test]
    fn cancellation_before_or_during_udisks_closes_without_claiming() {
        for during in [false, true] {
            let world = World::default();
            let cancel = AtomicBool::new(!during);
            let result = target().acquire(
                "4096",
                "Rescue",
                &cancel,
                |_| Ok(target()),
                &world,
                |request| {
                    cancel.store(true, Ordering::Release);
                    world.open(request)
                },
            );
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::Interrupted);
            world.assert_closed(usize::from(during), 0, 0);
        }
    }

    #[test]
    fn unsafe_disk_evidence_refuses_before_open() {
        type Change = fn(&mut Device);
        let cases: [(Change, &str); 8] = [
            (|d| d.mounted = true, "mounted"),
            (|d| d.removable = false, "fixed disk"),
            (|d| d.system = true, "system disk"),
            (|d| d.unavailable = Some(AccessError::InUse), "in use"),
            (|d| d.unavailable = Some(AccessError::ReadOnly), "read-only"),
            (
                |d| d.unavailable = Some(AccessError::Ignored),
                "ignored by UDisks2",
            ),
            (
                |d| d.unavailable = Some(AccessError::Inconsistent),
                "inconsistent device information",
            ),
            (|d| d.size_bytes = 0, "zero capacity"),
        ];
        for (change, reason) in cases {
            let world = World::default();
            let mut selected = target();
            change(&mut selected.devices[0]);
            let result = selected.acquire(
                "4096",
                "Rescue",
                &AtomicBool::new(false),
                |_| panic!("refreshed"),
                &world,
                |request| world.open(request),
            );
            let error = result.err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(error.to_string(), format!("device refused: {reason}"));
            world.assert_closed(0, 0, 0);
        }
    }

    #[test]
    fn actual_open_request_detects_missing_flags_and_wrong_variant_type() {
        let selected = target();
        let mut request = open_exclusive(&selected.identity);
        assert!(valid_request(&request));
        for option in [
            Value::I32(libc::O_CLOEXEC),
            Value::I32(libc::O_EXCL),
            Value::U32((libc::O_EXCL | libc::O_CLOEXEC) as u32),
        ] {
            request.options.insert("flags", option);
            assert!(!valid_request(&request));
        }
    }

    #[test]
    fn stale_or_unsuitable_returned_fd_is_closed() {
        let faults: [fn(&mut Metadata); 7] = [
            |m| m.block = false,
            |m| m.number = CHILD,
            |m| m.mode = libc::O_RDONLY,
            |m| m.mode |= libc::O_APPEND,
            |m| m.flags = 0,
            |m| m.size += 512,
            |m| m.sectors = (512, 512),
        ];
        for fault in faults {
            let world = World::default();
            let result = target().acquire(
                "4096",
                "Rescue",
                &AtomicBool::new(false),
                |_| Ok(target()),
                &world,
                |request| {
                    let mut file = world.open(request)?;
                    file.alter = Some(fault);
                    Ok(file)
                },
            );
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidData);
            world.assert_closed(1, 0, 0);
        }
        let world = World::default();
        let result = world.acquire(|world| world.0.lock().unwrap().disconnected = true);
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidData);
        world.assert_closed(1, 0, 0);
    }

    #[test]
    fn geometry_and_generation_checked_before_first_byte() -> io::Result<()> {
        let world = World::default();
        let mut disk = world.acquire(|_| {})?;
        assert!(disk.write(&[0; 512]).is_err());
        disk.seek(SeekFrom::Start(512))?;
        assert!(disk.write(&[0; 4096]).is_err());
        disk.rewind()?;
        world.0.lock().unwrap().disconnected = true;
        assert!(disk.write(&[0; 4096]).is_err());
        drop(disk);
        world.assert_closed(1, 1, 0);
        Ok(())
    }

    #[test]
    fn refuses_source_on_selected_disk_before_writing() -> io::Result<()> {
        let world = World::default();
        world.0.lock().unwrap().source_on_target = true;
        let disk = world.acquire(|_| {})?;
        let error = disk.check_source(&tempfile::tempfile()?).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        drop(disk);
        world.assert_closed(1, 1, 0);
        Ok(())
    }

    #[test]
    fn w3_guarded_writer() -> io::Result<()> {
        let world = World::default();
        let mut disk = world.acquire(|_| {})?;
        crate::verify_fixture(&mut disk)?;
        drop(disk);
        world.assert_closed(1, 1, 1);
        Ok(())
    }

    #[test]
    fn single_guard_survives_sync_and_full_readback() -> io::Result<()> {
        let world = World::default();
        let mut disk = world.acquire(|_| {})?;
        assert!(!world.start_writer(CHILD));
        let source = [0x5a; 4096];
        disk.write_all(&source)?;
        disk.sync_all()?;
        disk.rewind()?;
        assert!(!world.start_writer(DISK));
        let mut verified = [0; 4096];
        disk.read_exact(&mut verified)?;
        assert_eq!(verified, source);
        drop(disk);
        world.assert_closed(1, 1, 1);
        assert!(world.start_writer(CHILD));
        Ok(())
    }
}
