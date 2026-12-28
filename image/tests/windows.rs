#[path = "support/iso.rs"]
mod disc;
#[path = "support/wim.rs"]
mod fixture;
#[path = "support/virtual_file.rs"]
mod virtual_file;

use disc::{add, iso};
use fixture::wim;
use flintusk_image::{
    InstallMode, MediaObserver, MediaPhase, MediaProgress, WindowsOptions, allocate_fat32,
    create_fat32_directory, create_fat32_entry, format_fat32, install_windows_media,
    plan_windows_media,
};
use std::fs::File;
use std::io::{Cursor, ErrorKind, Read, Seek, SeekFrom, Write};

const OFFSET: u64 = 512;
const CAPACITY: u64 = 66_581 * 512;
const ROOT: u64 = OFFSET + 1056 * 512;

fn options(limit: u64) -> WindowsOptions {
    WindowsOptions {
        mode: InstallMode::Split(limit),
        ..WindowsOptions::new([9; 16])
    }
}

fn image() -> File {
    let mut file = tempfile::tempfile().unwrap();
    file.set_len(CAPACITY + 1024).unwrap();
    file.write_all(&[0xa5; 512]).unwrap();
    put(&mut file, OFFSET + CAPACITY, &[0x5a; 512]);
    format_fat32(&mut file, OFFSET, CAPACITY).unwrap();
    file
}

fn put(file: &mut File, at: u64, bytes: &[u8]) {
    file.seek(SeekFrom::Start(at)).unwrap();
    file.write_all(bytes).unwrap();
}

fn get(file: &mut File, at: u64, len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    file.seek(SeekFrom::Start(at)).unwrap();
    file.read_exact(&mut data).unwrap();
    data
}

fn word(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

fn cluster(entry: &[u8]) -> u32 {
    (word(entry, 20) << 16) | (word(entry, 26) & 0xffff)
}

fn extract(file: &mut File, entry: &[u8]) -> Vec<u8> {
    let mut current = cluster(entry);
    let size = word(entry, 28) as usize;
    let mut data = Vec::new();
    for _ in 0..size.div_ceil(512) {
        assert!((3..=65_526).contains(&current));
        data.extend(get(file, ROOT + u64::from(current - 2) * 512, 512));
        current = word(&get(file, OFFSET + 32 * 512 + u64::from(current) * 4, 4), 0);
    }
    assert_eq!(current, 0x0fff_ffff);
    assert!(data[size..].iter().all(|&b| b == 0));
    data.truncate(size);
    data
}

fn check_copies(file: &mut File, free: u32) {
    let info = get(file, OFFSET + 512, 512);
    assert_eq!(info, get(file, OFFSET + 7 * 512, 512));
    assert_eq!(word(&info, 488), free);
    assert_eq!(
        word(&info, 492),
        if free == 0 { u32::MAX } else { 65_527 - free }
    );
    assert_eq!(
        get(file, OFFSET + 32 * 512, 512 * 512),
        get(file, OFFSET + 544 * 512, 512 * 512)
    );
    assert_eq!(get(file, 0, 512), [0xa5; 512]);
    assert_eq!(get(file, OFFSET + CAPACITY, 512), [0x5a; 512]);
}

#[test]
fn fragmented_and_contiguous_installations_match_and_auto_preserves_input() {
    let payload = wim(&[(0, 1810), (2, 10), (0, 5)]);
    let mut reference = None;
    for fragmented in [true, false] {
        let mut source = Cursor::new(iso(&payload, fragmented));
        source.set_position(27);
        for config in [options(2076), WindowsOptions::new([9; 16])] {
            let mut file = image();
            let plan = plan_windows_media(&mut source, config).unwrap();
            assert_eq!(source.position(), 27);
            let result =
                install_windows_media(&mut source, &file, OFFSET, CAPACITY, config, &mut ())
                    .unwrap();
            assert_eq!(plan, result);
            assert_eq!(source.position(), 27);
            let root = get(&mut file, ROOT, 512);
            assert_eq!(&root[..11], b"SOURCES    ");
            assert_eq!(cluster(&root), 3);
            let dir = get(&mut file, ROOT + 512, 512);
            assert_eq!(&dir[..11], b".          ");
            assert_eq!(cluster(&dir), 3);
            assert_eq!(&dir[32..43], b"..         ");
            assert_eq!(cluster(&dir[32..]), 0);
            if plan.split {
                let mut parts = Vec::new();
                for (i, name) in [b"INSTALL SWM", b"INSTALL2SWM", b"INSTALL3SWM"]
                    .iter()
                    .enumerate()
                {
                    let slot = &dir[64 + i * 32..];
                    assert_eq!(&slot[..11], *name);
                    assert_eq!(slot[11], 0x20);
                    let bytes = extract(&mut file, slot);
                    assert_eq!(&bytes[..8], b"MSWIM\0\0\0");
                    assert_eq!(bytes.len(), [276, 2076, 271][i]);
                    assert_eq!(bytes[40], i as u8 + 1);
                    assert_eq!(bytes[42], 3);
                    assert_eq!(&bytes[24..40], &[9; 16]);
                    assert_eq!(bytes[208], [b'b', b'a', b'c'][i]);
                    parts.push(bytes);
                }
                assert_eq!(dir[160], 0);
                assert_eq!(reference.get_or_insert_with(|| parts.clone()), &parts);
                check_copies(&mut file, 65_524 - 8);
            } else {
                assert_eq!(&dir[64..75], b"INSTALL WIM");
                assert_eq!(extract(&mut file, &dir[64..]), payload);
                check_copies(&mut file, 65_524 - 1 - payload.len().div_ceil(512) as u32);
            }
        }
    }
}

#[test]
fn exact_free_space_and_one_cluster_short_with_or_without_sources() {
    let mut source = Cursor::new(iso(&wim(&[(0, 20), (2, 10)]), false));
    for existing in [false, true] {
        for short in [false, true] {
            let mut file = image();
            if existing {
                let parent = create_fat32_directory(&file, OFFSET, CAPACITY, 2, "SOURCES").unwrap();
                create_fat32_entry(&file, OFFSET, CAPACITY, parent, "BOOT.WIM", None, 0).unwrap();
            }
            let reserved = 65_524 - 3 + u64::from(short);
            allocate_fat32(&file, OFFSET, CAPACITY, reserved * 512).unwrap();
            let before = get(&mut file, 0, (ROOT + 1024) as usize);
            let result =
                install_windows_media(&mut source, &file, OFFSET, CAPACITY, options(286), &mut ());
            if short {
                assert_eq!(result.unwrap_err().kind(), ErrorKind::StorageFull);
                assert_eq!(get(&mut file, 0, before.len()), before);
                assert_eq!(get(&mut file, OFFSET + CAPACITY - 1024, 1024), [0; 1024]);
            } else {
                result.unwrap();
                if existing {
                    assert_eq!(get(&mut file, ROOT + 512 + 64, 11), b"BOOT    WIM");
                }
                check_copies(&mut file, 0);
            }
        }
    }
}

#[test]
fn exact_slots_deleted_entries_and_stale_siblings() {
    let mut source = Cursor::new(iso(&wim(&[(0, 20), (2, 10)]), false));
    for conflict in [
        None,
        Some("INSTALL.WIM"),
        Some("INSTALL9.SWM"),
        Some("INSTAL~1.SWM"),
    ] {
        let mut file = image();
        let dir = create_fat32_directory(&file, OFFSET, CAPACITY, 2, "SOURCES").unwrap();
        for i in 0..12 {
            create_fat32_entry(&file, OFFSET, CAPACITY, dir, &format!("F{i}"), None, 0).unwrap();
        }
        let name = conflict.unwrap_or("OTHER");
        create_fat32_entry(&file, OFFSET, CAPACITY, dir, name, None, 0).unwrap();
        let before = get(&mut file, 0, (ROOT + 2048) as usize);
        let run = |source: &mut Cursor<Vec<u8>>, file: &File| {
            install_windows_media(source, file, OFFSET, CAPACITY, options(286), &mut ())
        };
        assert!(run(&mut source, &file).is_err());
        assert_eq!(get(&mut file, 0, before.len()), before);
        put(&mut file, ROOT + 512 + 64, &[0xe5]);
        if conflict.is_some() {
            assert!(run(&mut source, &file).is_err());
        } else {
            run(&mut source, &file).unwrap();
            assert_eq!(get(&mut file, ROOT + 512 + 64, 11), b"INSTALL SWM");
            assert_eq!(get(&mut file, ROOT + 512 + 480, 11), b"INSTALL2SWM");
        }
    }
}

#[test]
fn preflight_errors_leave_allocations_and_free_data_untouched() {
    let mut file = image();
    let before = get(&mut file, 0, (ROOT + 8192) as usize);
    let small = iso(&wim(&[(0, 20), (2, 10)]), false);
    let mut missing = small.clone();
    missing[18 * 2048 + 33] = b'X';
    let mut ambiguous = small.clone();
    add(&mut ambiguous, 19, b"INSTALL.WIM", 26, 10, 0);
    let mut broken = small.clone();
    broken[24 * 2048] = b'X';
    for (bytes, limit, offset) in [
        (missing, 286, OFFSET),
        (ambiguous, 286, OFFSET),
        (broken, 286, OFFSET),
        (small.clone(), 285, OFFSET),
        (small.clone(), 286, 1),
        (small.clone(), 286, u64::MAX - 511),
        (small, 1 << 32, OFFSET),
        (iso(&wim(&[(0, 1); 10]), false), 267, OFFSET),
    ] {
        let mut source = Cursor::new(bytes);
        source.set_position(51);
        assert!(
            install_windows_media(
                &mut source,
                &file,
                offset,
                CAPACITY,
                options(limit),
                &mut (),
            )
            .is_err()
        );
        assert_eq!(source.position(), 51);
        assert_eq!(get(&mut file, 0, before.len()), before);
    }
}

struct Cancel(bool);

impl MediaObserver for Cancel {
    fn cancelled(&self) -> bool {
        self.0
    }
    fn progress(&mut self, p: MediaProgress) {
        self.0 |= p.phase == MediaPhase::Writing && p.bytes > 276;
    }
}

#[test]
fn cancelled_second_part_leaves_no_links_and_can_retry() {
    let mut source = Cursor::new(iso(&wim(&[(0, 20), (2, 10)]), false));
    source.set_position(79);
    let mut file = image();
    let before = get(&mut file, 0, (ROOT + 512) as usize);
    let err = install_windows_media(
        &mut source,
        &file,
        OFFSET,
        CAPACITY,
        options(286),
        &mut Cancel(false),
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Interrupted);
    assert_eq!(source.position(), 79);
    assert_eq!(get(&mut file, 0, before.len()), before);
    install_windows_media(&mut source, &file, OFFSET, CAPACITY, options(286), &mut ()).unwrap();
    check_copies(&mut file, 65_521);
}

#[test]
fn virtual_iso_reads_across_the_hole_into_the_lookup_prefix() {
    let mut source = large_iso(2048);
    source.seek(SeekFrom::End(-22)).unwrap();
    let mut bytes = [0xff; 22];
    source.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes[..2], &[0; 2]);
    assert_eq!(&bytes[2..], &wim(&[(0, 20), (2, 10)])[246..266]);
    assert_eq!(source.read(&mut bytes).unwrap(), 0);
}

struct VirtualIso {
    file: virtual_file::VirtualFile,
    fault: Option<(u64, usize)>,
}

impl Seek for VirtualIso {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(from)
    }
}

impl Read for VirtualIso {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let at = self.file.stream_position()?;
        if let Some((offset, skip)) = &mut self.fault
            && at == *offset
            && !bytes.is_empty()
        {
            if *skip == 0 {
                return Err(std::io::Error::other("late input failure"));
            }
            *skip -= 1;
        }
        self.file.read(bytes)
    }
}

fn large_iso(tail: u32) -> VirtualIso {
    large_iso_with(tail, |_| {})
}

fn large_iso_with(tail: u32, adjust: impl FnOnce(&mut [u8])) -> VirtualIso {
    let first = u32::MAX - 2047;
    let blocks = 40 + first / 2048;
    let mut input = wim(&[(0, 20), (2, 10)]);
    input[56..64].copy_from_slice(&(u64::from(first) - 20).to_le_bytes());
    let mut data = iso(&[0; 2049], true);
    data[40 * 2048..40 * 2048 + 246].copy_from_slice(&input[..246]);
    data[24 * 2048..24 * 2048 + 80].copy_from_slice(&input[266..]);
    let start = 19 * 2048;
    let section = start + usize::from(data[start]);
    let last = section + usize::from(data[section]);
    for (at, value) in [
        (16 * 2048 + 80, blocks),
        (section + 10, first),
        (last + 10, tail),
    ] {
        data[at..at + 4].copy_from_slice(&value.to_le_bytes());
        data[at + 4..at + 8].copy_from_slice(&value.to_be_bytes());
    }
    adjust(&mut data);
    let end = u64::from(blocks) * 2048;
    VirtualIso {
        file: virtual_file::VirtualFile::new(data, end)
            .with_segment(end - 20, input[246..266].to_vec()),
        fault: None,
    }
}

#[test]
fn extraction_rejects_hybrid_or_shadowed_windows_paths_before_formatting() {
    use flintusk_image::{DiskFormat, WindowsFiles, create_windows_image};

    for fault in 0..5 {
        let mut data = iso(&wim(&[(2, 10)]), false);
        match fault {
            0 => {
                data[450] = 0x17;
                data[458] = 192;
                data[510..512].copy_from_slice(&[0x55, 0xaa]);
                assert_eq!(
                    flintusk_image::detect_iso(&mut Cursor::new(&data)).unwrap(),
                    flintusk_image::IsoLayout::Hybrid
                );
            }
            1 => add(&mut data, 18, b"Sources", 29, 2048, 2),
            2 => add(&mut data, 19, b"install.wim", 29, 32, 0),
            3 => add(&mut data, 19, b"boot.WIM;1", 29, 32, 0),
            _ => add(&mut data, 21, b"bootX64.efi", 29, 32, 0),
        }
        let mut source = Cursor::new(data);
        source.set_position(37);
        let mut config = WindowsOptions::new([9; 16]);
        config.files = WindowsFiles::WithBoot;
        let mut output = tempfile::tempfile().unwrap();
        assert!(plan_windows_media(&mut source, config).is_err());
        let error = create_windows_image(
            &mut source,
            &mut output,
            CAPACITY,
            DiskFormat::Volume,
            config,
            &mut (),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(source.position(), 37);
        assert_eq!(output.metadata().unwrap().len(), 0);
    }
}

#[test]
fn fragmented_four_gib_plus_four_rejects_a_shadow_before_publication() {
    let mut source = large_iso_with(2052, |bytes| {
        add(bytes, 19, b"Install.wim;1", 30, 4, 0);
    });
    let mut file = image();
    let before = get(&mut file, 0, (ROOT + 512) as usize);
    let start = (1u64 << 32) + 4;
    source.seek(SeekFrom::Start(start)).unwrap();
    let error = install_windows_media(
        &mut source,
        &file,
        OFFSET,
        CAPACITY,
        WindowsOptions::new([9; 16]),
        &mut (),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert_eq!(source.stream_position().unwrap(), start);
    assert_eq!(get(&mut file, 0, before.len()), before);
    check_copies(&mut file, 65_524);
}

#[test]
fn recommends_larger_parts_only_when_the_default_cannot_fit_a_resource() {
    use flintusk_image::recommend_install_mode;
    assert_eq!(
        recommend_install_mode(&mut large_iso(2048)).unwrap(),
        InstallMode::Auto
    );
    let mut source = large_iso(2048);
    // The first lookup record straddles the two installer extents.
    let end = source.seek(SeekFrom::End(0)).unwrap();
    let size = 3_900_000_000u64;
    source.file = source
        .file
        .with_segment(end - 20, size.to_le_bytes().to_vec())
        .with_segment(end - 12, 4096u64.to_le_bytes().to_vec())
        .with_segment(end - 4, size.to_le_bytes()[..4].to_vec());
    assert_eq!(
        recommend_install_mode(&mut source).unwrap(),
        InstallMode::Split(u64::from(u32::MAX))
    );
}

#[test]
fn auto_threshold_and_fragmented_lookup_above_four_gib() {
    let config = WindowsOptions::new([9; 16]);
    let fitting = plan_windows_media(&mut large_iso(2047), config).unwrap();
    assert!(!fitting.split);
    assert_eq!(fitting.total_bytes, u64::from(u32::MAX));
    let mut oversized = large_iso(2048);
    let mut file = image();
    let plan =
        install_windows_media(&mut oversized, &file, OFFSET, CAPACITY, config, &mut ()).unwrap();
    assert!(plan.split);
    assert_eq!(plan.install_bytes, 1 << 32);
    assert_eq!(plan.total_bytes, 346);
    let entry = get(&mut file, ROOT + 512 + 64, 32);
    assert_eq!(&entry[..11], b"INSTALL SWM");
    let payload = extract(&mut file, &entry);
    assert_eq!(&payload[208..228], &[b'a'; 20]);
    assert_eq!(&payload[228..238], &[b'b'; 10]);
}

#[test]
fn boot_files_and_all_parts_share_the_same_transaction() {
    let mut source = large_iso(2049);
    source.seek(SeekFrom::Start(67)).unwrap();
    source.fault = Some((40 * 2048 + 208, 0));
    let mut file = image();
    let before = get(&mut file, 0, (ROOT + 512) as usize);
    let mut config = options(286);
    config.files = flintusk_image::WindowsFiles::WithBoot;
    let error =
        install_windows_media(&mut source, &file, OFFSET, CAPACITY, config, &mut ()).unwrap_err();
    assert_eq!(error.to_string(), "late input failure");
    assert_eq!(get(&mut file, 0, before.len()), before);
    assert_eq!(source.stream_position().unwrap(), 67);
    source.fault = None;
    install_windows_media(&mut source, &file, OFFSET, CAPACITY, config, &mut ()).unwrap();
    let sources = get(&mut file, ROOT + 512, 512);
    let boot = get(&mut file, ROOT + 3 * 512, 512);
    assert_eq!(&sources[64..75], b"BOOT    WIM");
    assert_eq!(extract(&mut file, &sources[64..]), b"boot");
    assert_eq!(&sources[96..107], b"INSTALL SWM");
    assert_eq!(extract(&mut file, &boot[64..]), b"efi");
}

fn tree_options() -> WindowsOptions {
    WindowsOptions {
        files: flintusk_image::WindowsFiles::Tree,
        ..WindowsOptions::new([8; 16])
    }
}

fn miniature() -> Vec<u8> {
    let mut bytes = iso(&wim(&[(2, 10), (0, 20)]), false);
    for (dir, name, block) in [(18, "SUPPORT", 26), (19, "EN-US", 27), (18, "BOOT", 28)] {
        add(&mut bytes, dir, name.as_bytes(), block, 2048, 2);
    }
    for (dir, name, block, text) in [
        (26, "HELP.TXT;1", 29, "help"),
        (27, "SETUP.MUI;1", 30, "language"),
        (28, "BCD;1", 31, "bcd"),
        (18, "SETUP.EXE;1", 32, "setup"),
    ] {
        add(
            &mut bytes,
            dir,
            name.as_bytes(),
            block,
            text.len() as u32,
            0,
        );
        let at = block as usize * 2048;
        bytes[at..at + text.len()].copy_from_slice(text.as_bytes());
    }
    add(&mut bytes, 26, b"EMPTY.;1", 33, 0, 0);
    bytes
}

fn lookup(file: &mut File, path: &[&[u8; 11]]) -> Vec<u8> {
    let mut at = ROOT;
    for (i, name) in path.iter().enumerate() {
        let dir = get(file, at, 512);
        let item = dir.chunks_exact(32).find(|e| &e[..11] == *name).unwrap();
        if i == path.len() - 1 {
            return item.to_vec();
        }
        assert_eq!(item[11], 0x10);
        at = ROOT + u64::from(cluster(item) - 2) * 512;
    }
    panic!("empty lookup")
}

#[test]
fn miniature_tree_copies_nested_contents_not_host_paths() {
    let mut source = Cursor::new(miniature());
    source.set_position(35);
    let tree = flintusk_image::read_iso_tree(&mut source).unwrap();
    assert_eq!(source.position(), 35);
    assert!(tree.windows(2).all(|p| p[0].path < p[1].path));
    let mut file = image();
    let result = install_windows_media(
        &mut source,
        &file,
        OFFSET,
        CAPACITY,
        tree_options(),
        &mut (),
    )
    .unwrap();
    assert_eq!(result.entries.len(), tree.len());
    for (path, data) in [
        (&[b"SUPPORT    ", b"HELP    TXT"][..], "help"),
        (
            &[b"SOURCES    ", b"EN-US      ", b"SETUP   MUI"][..],
            "language",
        ),
        (&[b"BOOT       ", b"BCD        "][..], "bcd"),
        (&[b"SETUP   EXE"][..], "setup"),
        (&[b"EFI        ", b"BOOT       ", b"BOOTX64 EFI"][..], "efi"),
        (&[b"SOURCES    ", b"BOOT    WIM"][..], "boot"),
    ] {
        let entry = lookup(&mut file, path);
        assert_eq!(extract(&mut file, &entry), data.as_bytes());
    }
    let empty = lookup(&mut file, &[b"SUPPORT    ", b"EMPTY      "]);
    assert_eq!((cluster(&empty), word(&empty, 28)), (0, 0));
    let install = lookup(&mut file, &[b"SOURCES    ", b"INSTALL WIM"]);
    assert_eq!(extract(&mut file, &install), wim(&[(2, 10), (0, 20)]));
    assert_eq!(source.position(), 35);
}

#[test]
fn malformed_late_tree_never_touches_output() {
    let mut file = image();
    let before = get(&mut file, 0, (ROOT + 20 * 512) as usize);
    let mut cases = Vec::new();
    for (name, block, size, flags) in [
        ("help.TXT", 34, 1, 0),
        ("FILE;2", 34, 1, 0),
        ("..;1", 34, 1, 0),
        ("NUL.TXT", 34, 1, 0),
        ("A:B", 34, 1, 0),
        ("NEXT", 18, 2048, 2),
        ("DUP", 29, 1, 0),
        ("BAD", 48, 1, 0),
        ("LINK", 34, 1, 4),
    ] {
        let mut bytes = miniature();
        add(&mut bytes, 26, name.as_bytes(), block, size, flags);
        cases.push(bytes);
    }
    let mut rock_ridge = miniature();
    let record = 27 * 2048;
    rock_ridge[record] += 8;
    cases.push(rock_ridge);
    let mut supplementary = miniature();
    supplementary[17 * 2048] = 2;
    cases.push(supplementary);
    let mut deep = miniature();
    for block in 33..47 {
        let parent = if block == 33 { 26 } else { block - 1 };
        add(&mut deep, parent, b"NEST", block as u32, 2048, 2);
    }
    cases.push(deep);
    for case in cases {
        let mut source = Cursor::new(case);
        source.set_position(67);
        assert!(
            install_windows_media(
                &mut source,
                &file,
                OFFSET,
                CAPACITY,
                tree_options(),
                &mut (),
            )
            .is_err()
        );
        assert_eq!(source.position(), 67);
        assert_eq!(get(&mut file, 0, before.len()), before);
    }
}

#[test]
fn tree_substitutes_only_the_fragmented_installation() {
    let mut config = tree_options();
    config.mode = InstallMode::Split(2076);
    let mut source = Cursor::new(iso(&wim(&[(2, 10), (0, 1810)]), true));
    let mut file = image();
    let plan =
        install_windows_media(&mut source, &file, OFFSET, CAPACITY, config, &mut ()).unwrap();
    assert!(plan.split);
    assert!(!plan.entries.iter().any(|e| e.path == "SOURCES/INSTALL.WIM"));
    let entry = lookup(&mut file, &[b"SOURCES    ", b"INSTALL2SWM"]);
    assert_eq!(extract(&mut file, &entry)[208..2018], [b'b'; 1810]);
}

fn decode_long(slots: &[u8]) -> String {
    let sequence: Vec<_> = slots.chunks_exact(32).collect();
    let (short, fragments) = sequence.split_last().unwrap();
    let sum = short[..11]
        .iter()
        .fold(0u8, |n, byte| n.rotate_right(1).wrapping_add(*byte));
    let mut units = Vec::new();
    for (i, slot) in fragments.iter().rev().enumerate() {
        let last = i + 1 == fragments.len();
        assert_eq!(slot[0], (i as u8 + 1) | if last { 0x40 } else { 0 });
        assert_eq!(&slot[11..14], &[15, 0, sum]);
        assert_eq!(slot[26..28], [0, 0]);
        for pos in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30] {
            units.push(u16::from_le_bytes([slot[pos], slot[pos + 1]]));
        }
    }
    if let Some(end) = units.iter().position(|&u| u == 0) {
        assert!(units[end + 1..].iter().all(|&u| u == 0xffff));
        units.truncate(end);
    }
    String::from_utf16(&units).unwrap()
}

#[test]
fn tenth_part_crosses_the_directory_boundary_and_skips_an_existing_alias() {
    let mut source = Cursor::new(iso(&wim(&[(0, 1); 10]), false));
    let mut config = options(267);
    assert!(plan_windows_media(&mut source, config).is_err());
    config.names = flintusk_image::Fat32Names::Long;
    let mut file = image();
    let dir = create_fat32_directory(&file, OFFSET, CAPACITY, 2, "SOURCES").unwrap();
    for name in ["INSTAL~1.SWM", "A", "B", "C"] {
        create_fat32_entry(&file, OFFSET, CAPACITY, dir, name, None, 0).unwrap();
    }
    install_windows_media(&mut source, &file, OFFSET, CAPACITY, config, &mut ()).unwrap();
    let tail = word(&get(&mut file, OFFSET + 32 * 512 + 12, 4), 0);
    assert_eq!(tail, 14);
    let mut bytes = get(&mut file, ROOT + 512 + 480, 32);
    bytes.extend(get(&mut file, ROOT + u64::from(tail - 2) * 512, 64));
    assert_eq!(decode_long(&bytes[..64]), "INSTALL10.SWM");
    assert_eq!(&bytes[32..43], b"INSTAL~2SWM");
    assert_eq!(bytes[64], 0);
    assert_eq!(extract(&mut file, &bytes[32..])[40], 10);
    check_copies(&mut file, 65_524 - 12);
    let error =
        install_windows_media(&mut source, &file, OFFSET, CAPACITY, config, &mut ()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::AlreadyExists);
}

#[test]
fn long_tree_preserves_case_ordinal_order_and_distinct_aliases() {
    let mut data = iso(&wim(&[(2, 12)]), false);
    for (n, text) in ["Mixed name for setup.txt;1", "Mixed name for tools.txt;1"]
        .iter()
        .enumerate()
    {
        add(&mut data, 18, text.as_bytes(), 34 + n as u32, 2, 0);
    }
    let mut config = tree_options();
    config.names = flintusk_image::Fat32Names::Long;
    let mut file = image();
    install_windows_media(
        &mut Cursor::new(data),
        &file,
        OFFSET,
        CAPACITY,
        config,
        &mut (),
    )
    .unwrap();
    let root = get(&mut file, ROOT, 512);
    let start = root.chunks_exact(32).position(|e| e[11] == 15).unwrap() * 32;
    let first = &root[start..start + 96];
    let second = &root[start + 96..start + 192];
    assert_eq!(decode_long(first), "Mixed name for setup.txt");
    assert_eq!(decode_long(second), "Mixed name for tools.txt");
    assert_ne!(first[64..75], second[64..75]);
}

#[test]
fn fragmented_lookup_and_xml_across_four_gib_match_every_contiguous_swm() {
    fn installed_parts(mut source: impl Read + Seek, install_bytes: u64) -> [Vec<u8>; 2] {
        let start = install_bytes + 17;
        source.seek(SeekFrom::Start(start)).unwrap();
        let mut file = image();
        let plan =
            install_windows_media(&mut source, &file, OFFSET, CAPACITY, options(286), &mut ())
                .unwrap();
        assert_eq!(source.stream_position().unwrap(), start);
        assert!(plan.split);
        assert_eq!(plan.install_bytes, install_bytes);
        assert_eq!(plan.total_bytes, 276 + 286);

        let root = get(&mut file, ROOT, 32);
        assert_eq!(&root[..11], b"SOURCES    ");
        assert_eq!(cluster(&root), 3);
        let dir = get(&mut file, ROOT + 512, 512);
        assert_eq!(&dir[64..75], b"INSTALL SWM");
        assert_eq!(&dir[96..107], b"INSTALL2SWM");
        assert_eq!(dir[128], 0);
        check_copies(&mut file, 65_524 - 3);
        [
            extract(&mut file, &dir[64..96]),
            extract(&mut file, &dir[96..128]),
        ]
    }

    let boundary = 1u64 << 32;
    let mut fragmented = large_iso_with(2048, |data| {
        let sources = 19 * 2048;
        let first = sources + usize::from(data[sources]);
        let second = first + usize::from(data[first]);
        data[second + 25] = 0x80;
        add(data, 19, b"INSTALL.WIM;1", 30, 4, 0);

        // Split XML between blocks 24 and 30 at logical WIM offset 2^32.
        let (low, first_extent) = data.split_at_mut(40 * 2048);
        first_extent[80..88].copy_from_slice(&(boundary - 4).to_le_bytes());
        low[25 * 2048 - 4..25 * 2048].swap_with_slice(&mut first_extent[238..242]);
        low[30 * 2048..30 * 2048 + 4].swap_with_slice(&mut first_extent[242..246]);
    });

    let parts = installed_parts(&mut fragmented, boundary + 4);
    let compact = Cursor::new(iso(&wim(&[(0, 20), (2, 10)]), false));
    assert_eq!(parts, installed_parts(compact, 346));
    assert_eq!(&parts[0][208..218], &[b'b'; 10]);
    assert_eq!(&parts[1][208..228], &[b'a'; 20]);
    for (bytes, part, length, hash) in [
        (&parts[0], 1u8, 276usize, 0x22u8),
        (&parts[1], 2, 286, 0x21),
    ] {
        assert_eq!(bytes.len(), length);
        let table = length - 50 - 8;
        assert_eq!(&bytes[40..44], &[part, 0, 2, 0]);
        assert_eq!(&bytes[56..64], &(table as u64).to_le_bytes());
        assert_eq!(&bytes[80..88], &((table + 50) as u64).to_le_bytes());
        assert_eq!(&bytes[table + 24..table + 26], &[part, 0]);
        assert_eq!(&bytes[table + 30..table + 50], &[hash; 20]);
        assert_eq!(&bytes[table + 50..], b"xml-data");
    }

    let mut config = options(286);
    config.files = flintusk_image::WindowsFiles::WithBoot;
    let mut file = image();
    let before = get(&mut file, 0, (ROOT + 512) as usize);
    let start = boundary + 31;
    fragmented.seek(SeekFrom::Start(start)).unwrap();
    // Let part one copy the XML tail, then fail at the same logical offset in part two.
    fragmented.fault = Some((30 * 2048, 1));
    let error = install_windows_media(&mut fragmented, &file, OFFSET, CAPACITY, config, &mut ())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Other);
    assert_eq!(error.to_string(), "late input failure");
    assert_eq!(fragmented.stream_position().unwrap(), start);
    assert_eq!(get(&mut file, 0, before.len()), before);
    check_copies(&mut file, 65_524);
    // The complete first part reached disk, but its cluster is still unlinked.
    let staged = get(&mut file, ROOT + 512, 7 * 512);
    assert!(
        staged
            .chunks_exact(512)
            .any(|block| block.starts_with(&parts[0]))
    );

    fragmented.fault = None;
    let plan =
        install_windows_media(&mut fragmented, &file, OFFSET, CAPACITY, config, &mut ()).unwrap();
    assert_eq!(fragmented.stream_position().unwrap(), start);
    assert!(plan.split);
    assert_eq!(plan.install_bytes, boundary + 4);
    for (path, expected) in [
        (
            &[b"EFI        ", b"BOOT       ", b"BOOTX64 EFI"][..],
            &b"efi"[..],
        ),
        (&[b"SOURCES    ", b"BOOT    WIM"][..], &b"boot"[..]),
        (&[b"SOURCES    ", b"INSTALL SWM"][..], parts[0].as_slice()),
        (&[b"SOURCES    ", b"INSTALL2SWM"][..], parts[1].as_slice()),
    ] {
        let entry = lookup(&mut file, path);
        assert_eq!(extract(&mut file, &entry), expected);
    }
    check_copies(&mut file, 65_524 - 7);
}

#[test]
fn tree_rejects_reserved_and_shadowed_install_aliases_before_output() {
    use flintusk_image::{DiskFormat, Fat32Names, plan_media_image};
    for names in [
        &["INSTAL~1.WIM;1"][..],
        &["MIXED name.txt;1", "MIXEDN~1.TXT;1"][..],
    ] {
        let mut data = iso(&wim(&[(2, 12)]), false);
        for (n, name) in names.iter().enumerate() {
            add(&mut data, 19, name.as_bytes(), 34 + n as u32, 2, 0);
        }
        let mut source = Cursor::new(data);
        source.set_position(17);
        let mut config = tree_options();
        config.names = Fat32Names::Long;
        let mut file = image();
        let before = get(&mut file, ROOT, 512);
        let plan = plan_windows_media(&mut source, config);
        let fresh = plan_media_image(&mut source, CAPACITY, DiskFormat::Volume, config);
        let install = install_windows_media(&mut source, &file, OFFSET, CAPACITY, config, &mut ());
        for result in [plan.map(drop), fresh.map(drop), install.map(drop)] {
            assert_eq!(
                result.unwrap_err().kind(),
                ErrorKind::AlreadyExists,
                "{names:?}"
            );
        }
        assert_eq!(source.position(), 17);
        assert_eq!(get(&mut file, ROOT, 512), before);
    }
}
