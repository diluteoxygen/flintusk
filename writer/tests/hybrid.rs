#[path = "../../image/tests/support/iso.rs"]
mod disc;
#[path = "../../image/tests/support/wim.rs"]
mod fixture;

use flintusk_image::{DiskFormat, MediaObserver, MediaPhase, MediaProgress, WindowsOptions};
use flintusk_writer::{MediaOperation, MediaOutcome, Phase, copy_hybrid_image};
use std::cell::Cell;
use std::fs;
use std::io::{self, Cursor, Read, Seek, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

fn image() -> Vec<u8> {
    let mut bytes = vec![0x33; 20 * 2048];
    bytes[..512].fill(0);
    bytes[450] = 0x17;
    bytes[458] = 80;
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    bytes[16 * 2048..16 * 2048 + 7].copy_from_slice(b"\x01CD001\x01");
    bytes[17 * 2048..17 * 2048 + 7].copy_from_slice(b"\xffCD001\x01");
    bytes
}

#[test]
fn verified_regular_file_copy_and_rewind() {
    let mut source = Cursor::new(image());
    source.set_position(23);
    let mut target = tempfile::tempfile().unwrap();
    let mut phases = Vec::new();
    let count = copy_hybrid_image(&mut source, &mut target, &AtomicBool::new(false), |p| {
        phases.push(p.phase)
    })
    .unwrap();
    assert_eq!(source.position(), 23);
    assert_eq!(phases, [Phase::Writing, Phase::Verifying]);
    assert_eq!(count, 20 * 2048);
    target.rewind().unwrap();
    let mut copied = Vec::new();
    target.read_to_end(&mut copied).unwrap();
    assert_eq!(copied, image());
    assert!(copy_hybrid_image(&mut source, &mut target, &AtomicBool::new(false), |_| {}).is_err());
}

#[test]
fn unknown_and_plain_inputs_are_never_raw_copied_and_cancellation_is_observed() {
    let mut plain = image();
    plain[..512].fill(0);
    let cancel = AtomicBool::new(false);
    let mut file = tempfile::tempfile().unwrap();
    for bytes in [plain, vec![0; 123]] {
        assert!(copy_hybrid_image(&mut Cursor::new(bytes), &mut file, &cancel, |_| {}).is_err());
        assert_eq!(file.metadata().unwrap().len(), 0);
    }
    let mut input = Cursor::new(image());
    assert!(
        copy_hybrid_image(&mut input, &mut file, &cancel, |progress| {
            assert_eq!(progress.phase, Phase::Writing);
            cancel.store(true, Ordering::Relaxed);
        })
        .is_err()
    );
    assert_eq!(input.position(), 0);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Continue,
    Cancel(MediaPhase),
    Compete,
}

struct Watch<'a> {
    destination: &'a Path,
    phases: Vec<MediaPhase>,
    action: Action,
}

impl MediaObserver for Watch<'_> {
    fn progress(&mut self, event: MediaProgress) {
        self.phases.push(event.phase);
        if event.phase == MediaPhase::Planning {
            assert_eq!((event.bytes, event.total), (0, None));
        }
        if event.phase == MediaPhase::Published {
            assert_eq!(fs::read(self.destination).unwrap(), image());
            assert_eq!(Some(event.bytes), event.total);
        } else {
            assert!(!self.destination.try_exists().unwrap());
        }
        if self.action == Action::Compete && event.phase == MediaPhase::Finalizing {
            fs::write(self.destination, b"existing").unwrap();
        }
    }

    fn cancelled(&self) -> bool {
        matches!(self.action, Action::Cancel(phase) if Some(&phase) == self.phases.last())
    }
}

#[test]
fn host_publication_follows_verification_and_honors_late_cancel_and_races() {
    use MediaPhase::{Finalizing, Planning, Published, Verifying, Writing};
    for action in [
        Action::Continue,
        Action::Cancel(Verifying),
        Action::Cancel(Finalizing),
        Action::Cancel(Published),
        Action::Compete,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.iso");
        let output = dir.path().join("output.img");
        fs::write(&input, image()).unwrap();
        let mut watch = Watch {
            destination: &output,
            phases: vec![],
            action,
        };
        let result = MediaOperation::Hybrid(&input, &output).run(&mut watch);
        match action {
            Action::Continue | Action::Cancel(Published) => {
                assert_eq!(result.unwrap(), MediaOutcome::Hybrid(40_960));
                assert_eq!(
                    watch.phases,
                    [Planning, Writing, Verifying, Finalizing, Published]
                );
            }
            Action::Cancel(phase) => {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
                assert_eq!(watch.phases.last(), Some(&phase));
                assert!(!output.try_exists().unwrap());
            }
            Action::Compete => {
                assert!(result.is_err());
                assert!(!watch.phases.contains(&Published));
                assert_eq!(fs::read(&output).unwrap(), b"existing");
            }
        }
        let count = 1 + usize::from(output.try_exists().unwrap());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), count);
    }
}

#[test]
#[cfg(unix)]
fn staging_substitution_neither_publishes_nor_removes_a_rival() {
    struct Swap<'a> {
        dir: &'a Path,
        rival: Option<std::path::PathBuf>,
        cancel: bool,
    }
    impl MediaObserver for Swap<'_> {
        fn progress(&mut self, event: MediaProgress) {
            assert_ne!(event.phase, MediaPhase::Published);
            if event.phase == MediaPhase::Finalizing {
                let path = fs::read_dir(self.dir)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .find(|p| p.extension().is_some_and(|ext| ext == "partial"))
                    .unwrap();
                fs::rename(&path, self.dir.join("moved")).unwrap();
                fs::write(&path, vec![0x7f; image().len()]).unwrap();
                self.rival = Some(path);
            }
        }

        fn cancelled(&self) -> bool {
            self.cancel && self.rival.is_some()
        }
    }
    for cancel in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.iso");
        let output = dir.path().join("output.img");
        fs::write(&input, image()).unwrap();
        let mut swap = Swap {
            dir: dir.path(),
            rival: None,
            cancel,
        };
        let error = MediaOperation::Hybrid(&input, &output)
            .run(&mut swap)
            .unwrap_err();
        assert!(error.to_string().contains("uncertain"));
        assert_ne!(error.kind(), io::ErrorKind::Interrupted);
        assert!(!output.try_exists().unwrap());
        assert_eq!(
            fs::read(swap.rival.unwrap()).unwrap(),
            vec![0x7f; image().len()]
        );
        assert_eq!(fs::read(dir.path().join("moved")).unwrap(), image());
    }
}

#[test]
fn exclusive_publication_loses_race_after_last_path_check() {
    struct Rival<'a> {
        destination: &'a Path,
        finalizing: bool,
        checked: Cell<bool>,
    }

    impl MediaObserver for Rival<'_> {
        fn progress(&mut self, event: MediaProgress) {
            assert_ne!(event.phase, MediaPhase::Published);
            self.finalizing = event.phase == MediaPhase::Finalizing;
        }

        fn check(&self) -> io::Result<()> {
            // The first check follows Finalizing; the second follows the host path check.
            if self.finalizing && self.checked.replace(true) {
                let mut file = fs::File::create_new(self.destination).unwrap();
                file.write_all(b"rival").unwrap();
            }
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.iso");
    let output = dir.path().join("output.img");
    fs::write(&input, image()).unwrap();
    let mut rival = Rival {
        destination: &output,
        finalizing: false,
        checked: Cell::new(false),
    };
    let error = MediaOperation::Hybrid(&input, &output)
        .run(&mut rival)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert!(
        error.raw_os_error().is_some(),
        "expected a filesystem conflict, not preflight"
    );
    assert_eq!(fs::read(&output).unwrap(), b"rival");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn fat_publication_reports_once_and_keeps_output_on_reporting_failure() {
    struct Reporter<'a> {
        destination: &'a Path,
        published: bool,
    }

    impl MediaObserver for Reporter<'_> {
        fn progress(&mut self, event: MediaProgress) {
            assert!(!self.published);
            self.published = event.phase == MediaPhase::Published;
            assert_eq!(self.destination.try_exists().unwrap(), self.published);
        }

        fn check(&self) -> io::Result<()> {
            if self.published {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "report lost"));
            }
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.iso");
    let output = dir.path().join("output.img");
    fs::write(&input, disc::iso(&fixture::wim(&[(0, 20), (2, 10)]), false)).unwrap();
    let mut reporter = Reporter {
        destination: &output,
        published: false,
    };
    let operation = MediaOperation::Image {
        input: &input,
        output: Some(&output),
        capacity: 36 * 1024 * 1024,
        format: DiskFormat::Volume,
        options: WindowsOptions::new([7; 16]),
    };
    let error = operation.run(&mut reporter).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(error.to_string().contains("published"));
    assert!(error.to_string().contains("report lost"));
    assert!(reporter.published);
    MediaOperation::Inspect(&output).run(&mut ()).unwrap();
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}
