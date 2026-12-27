use super::*;
use crate::fat32::read_exact_at;
use crate::{create_fat32_directory, format_fat32};

const CAPACITY: u64 = 66_581 * 512;

fn with_sibling() -> File {
    let mut file = tempfile::tempfile().unwrap();
    file.set_len(CAPACITY).unwrap();
    format_fat32(&mut file, 0, CAPACITY).unwrap();
    create_fat32_directory(&file, 0, CAPACITY, 2, "SIBLING").unwrap();
    file
}

#[test]
fn long_budget_counts_untouched_siblings_and_reused_parents_once() {
    let file = with_sibling();
    create_fat32_directory(&file, 0, CAPACITY, 2, "PARENT").unwrap();
    let entries = [
        MediaEntry {
            path: "PARENT".into(),
            is_dir: true,
            size_bytes: 0,
        },
        MediaEntry {
            path: "PARENT/NEW".into(),
            is_dir: true,
            size_bytes: 0,
        },
    ];
    let prepare = |mode, clusters: usize| {
        Batch::prepare_with_limit(&file, 0, CAPACITY, &entries, mode, clusters * 512)
    };
    // Strict staging charges only root, PARENT and NEW.
    assert!(prepare(Fat32Names::Strict, 2).is_err());
    prepare(Fat32Names::Strict, 3).unwrap();
    assert!(prepare(Fat32Names::Long, 3).is_err());
    prepare(Fat32Names::Long, 4).unwrap().publish(&()).unwrap();
    prepare(Fat32Names::Long, 4).unwrap();
}

#[test]
fn long_budget_charges_root_growth_and_revalidates_the_full_chain() {
    let file = with_sibling();
    // SIBLING leaves 15 slots in the first root cluster.
    let entries: Vec<_> = (0..16)
        .map(|i| MediaEntry {
            path: format!("FILE{i}"),
            is_dir: false,
            size_bytes: 0,
        })
        .collect();
    let prepare = |count: usize, clusters: usize| {
        Batch::prepare_with_limit(
            &file,
            0,
            CAPACITY,
            &entries[..count],
            Fat32Names::Long,
            clusters * 512,
        )
    };
    prepare(15, 2).unwrap();
    assert!(prepare(16, 2).is_err());
    prepare(16, 3).unwrap().publish(&()).unwrap();
    assert!(prepare(0, 2).is_err());
    prepare(0, 3).unwrap();
}

struct Fault<'a> {
    file: &'a File,
    writes: usize,
    fail_at: usize,
    fail_recovery: bool,
    syncs: usize,
    fail_sync: usize,
}

impl MetadataIo for Fault<'_> {
    fn put(&mut self, mut at: u64, bytes: &[u8]) -> io::Result<()> {
        self.writes += 1;
        if self.writes == self.fail_at || (self.fail_recovery && self.writes > self.fail_at) {
            // Tear the first live directory record too, not just the FAT.
            let n = bytes.len().min(87);
            write_all_at(self.file, &bytes[..n.saturating_sub(1)], &mut at)?;
            return Err(io::Error::other("torn metadata"));
        }
        write_all_at(self.file, bytes, &mut at)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.syncs += 1;
        if self.syncs == self.fail_sync {
            return Err(io::Error::other("sync failed"));
        }
        self.file.sync_all()
    }
}

fn transaction(file: &File) -> Batch<'_> {
    let entries = [
        MediaEntry {
            path: "SOURCES".into(),
            is_dir: true,
            size_bytes: 0,
        },
        MediaEntry {
            path: "SOURCES/INSTALL.SWM".into(),
            is_dir: false,
            size_bytes: 513,
        },
        MediaEntry {
            path: "SOURCES/INSTALL2.SWM".into(),
            is_dir: false,
            size_bytes: 1,
        },
    ];
    let batch = Batch::prepare(file, 0, CAPACITY, &entries, Fat32Names::Strict).unwrap();
    for (i, n) in [(1, 513), (2, 1)] {
        let mut out = batch.writer(i).unwrap();
        std::io::Write::write_all(&mut out, &vec![0xaa; n]).unwrap();
        batch.finish(out).unwrap();
    }
    batch
}

#[test]
fn every_commit_write_and_sync_is_recoverable_including_directory_prefixes() {
    for exists in [false, true] {
        for fail in 1..=7 {
            let mut file = tempfile::tempfile().unwrap();
            file.set_len(CAPACITY).unwrap();
            format_fat32(&mut file, 0, CAPACITY).unwrap();
            if exists {
                create_fat32_directory(&file, 0, CAPACITY, 2, "SOURCES").unwrap();
            }
            let mut before = vec![0; 512 * (1057 + usize::from(exists))];
            read_exact_at(&file, &mut before, 0).unwrap();
            let batch = transaction(&file);
            let mut io = Fault {
                file: &file,
                writes: 0,
                fail_at: if fail <= 5 {
                    fail + usize::from(!exists)
                } else {
                    usize::MAX
                },
                fail_recovery: false,
                syncs: 0,
                fail_sync: if fail > 5 { fail - 4 } else { 0 },
            };
            let error = batch.publish_with(&mut io, &()).unwrap_err();
            assert!(matches!(
                error
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<Fat32CommitError>()),
                Some(Fat32CommitError::Recovered(_))
            ));
            let mut after = vec![0; before.len()];
            read_exact_at(&file, &mut after, 0).unwrap();
            assert!(before == after);
            transaction(&file).publish(&()).unwrap();
        }
    }
}

#[test]
fn rollback_io_failure_marks_image_uncertain() {
    let mut file = tempfile::tempfile().unwrap();
    file.set_len(CAPACITY).unwrap();
    format_fat32(&mut file, 0, CAPACITY).unwrap();
    let mut io = Fault {
        file: &file,
        writes: 0,
        fail_at: 3,
        fail_recovery: true,
        syncs: 0,
        fail_sync: 0,
    };
    let err = transaction(&file).publish_with(&mut io, &()).unwrap_err();
    assert!(matches!(
        err.get_ref()
            .and_then(|e| e.downcast_ref::<Fat32CommitError>()),
        Some(Fat32CommitError::Uncertain { .. })
    ));
}

#[test]
fn growing_a_root_restores_the_original_link_on_a_short_directory_write() {
    let mut file = tempfile::tempfile().unwrap();
    file.set_len(CAPACITY).unwrap();
    format_fat32(&mut file, 0, CAPACITY).unwrap();
    let entries: Vec<_> = (0..8)
        .map(|i| MediaEntry {
            path: format!("Long directory {i}"),
            is_dir: true,
            size_bytes: 0,
        })
        .collect();
    let mut before = vec![0; 1057 * 512];
    read_exact_at(&file, &mut before, 0).unwrap();
    let batch = Batch::prepare(&file, 0, CAPACITY, &entries, Fat32Names::Long).unwrap();
    let mut io = Fault {
        file: &file,
        writes: 0,
        // 8 children, root extension, 2 mirrors + 2 root links, 2 FSInfo, root.
        fail_at: 16,
        fail_recovery: false,
        syncs: 0,
        fail_sync: 0,
    };
    let error = batch.publish_with(&mut io, &()).unwrap_err();
    assert!(error.to_string().contains("restored"));
    let mut after = vec![0; before.len()];
    read_exact_at(&file, &mut after, 0).unwrap();
    assert!(before == after);
    batch.publish(&()).unwrap();
    Batch::prepare(&file, 0, CAPACITY, &entries, Fat32Names::Long).unwrap();
}

#[test]
fn cancelling_after_the_live_sources_write_restores_directory_growth() {
    struct CancelOnLiveSlot<'a> {
        file: &'a File,
        at: u64,
    }

    impl MediaObserver for CancelOnLiveSlot<'_> {
        fn cancelled(&self) -> bool {
            let mut name = [0; 11];
            read_exact_at(self.file, &mut name, self.at).unwrap();
            &name == b"LANG0013   "
        }
    }

    let mut file = tempfile::tempfile().unwrap();
    file.set_len(CAPACITY).unwrap();
    format_fat32(&mut file, 0, CAPACITY).unwrap();
    let sources = create_fat32_directory(&file, 0, CAPACITY, 2, "SOURCES").unwrap();
    let mut entries = vec![MediaEntry {
        path: "SOURCES".into(),
        is_dir: true,
        size_bytes: 0,
    }];
    // After the two dot entries, LANG0013 fills the live cluster and LANG0014 needs a new one.
    entries.extend((0..15).map(|i| MediaEntry {
        path: format!("SOURCES/LANG{i:04}"),
        is_dir: true,
        size_bytes: 0,
    }));
    let prepare = || Batch::prepare(&file, 0, CAPACITY, &entries, Fat32Names::Long).unwrap();
    let batch = prepare();
    let tail = batch.links[&sources];
    let end = batch.position(sources) + batch.cluster_bytes;
    let observer = CancelOnLiveSlot {
        file: &file,
        at: end - 32,
    };
    // Both FSInfo sectors, both FATs, root and SOURCES, but no staged free clusters.
    let snapshot = || {
        let mut bytes = vec![0; end as usize];
        read_exact_at(&file, &mut bytes, 0).unwrap();
        bytes
    };
    let before = snapshot();
    assert!(!observer.cancelled());
    let error = batch.publish_with(&mut &file, &observer).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    assert!(matches!(
        error.get_ref().and_then(|e| e.downcast_ref::<Fat32CommitError>()),
        Some(Fat32CommitError::Recovered(cause)) if cause.kind() == ErrorKind::Interrupted
    ));
    assert!(snapshot() == before);

    prepare().publish(&()).unwrap();
    assert!(observer.cancelled());
    for fat in batch.fats {
        assert_eq!(crate::fat32::fat_link(&file, fat, sources).unwrap(), tail);
    }
}
