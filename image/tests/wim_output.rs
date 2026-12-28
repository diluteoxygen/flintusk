#[path = "support/wim.rs"]
mod fixture;

use fixture::wim;
use flintusk_image::{
    IsoEntry, IsoFileExtents, MediaObserver, MediaPhase, MediaProgress, WimDirectory, WimFile,
    WimSink, plan_wim_output, write_wim_split,
};
use std::fs;
use std::io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom, Write};

const GUID: [u8; 16] = *b"0123456789abcdef";

fn number(bytes: &[u8], at: usize, width: usize) -> u64 {
    bytes[at..at + width]
        .iter()
        .rev()
        .fold(0, |n, &b| n * 256 + u64::from(b))
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Fault {
    #[default]
    None,
    Zero,
    Flush,
    Finish,
    Open,
    Publish,
    Cleanup,
}

struct ShortWriter {
    bytes: Vec<u8>,
    interrupts: usize,
    fault: Fault,
}

impl Write for ShortWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.interrupts != 0 {
            self.interrupts -= 1;
            return Err(ErrorKind::Interrupted.into());
        }
        if self.fault == Fault::Zero {
            return Ok(0);
        }
        self.bytes.write(&bytes[..bytes.len().min(7)])
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.fault == Fault::Flush {
            return Err(io::Error::other("flush"));
        }
        Ok(())
    }
}

#[derive(Default)]
struct Memory {
    events: Vec<&'static str>,
    bytes: Vec<Vec<u8>>,
    fault: Fault,
}

impl WimSink for Memory {
    type Writer = ShortWriter;

    fn stage(&mut self, file: &WimFile) -> io::Result<ShortWriter> {
        self.events.push("stage");
        let fault = if file.part_number == 2 {
            self.fault
        } else {
            Fault::None
        };
        if fault == Fault::Open {
            return Err(io::Error::other("open"));
        }
        Ok(ShortWriter {
            bytes: Vec::new(),
            interrupts: 3,
            fault,
        })
    }

    fn finish(&mut self, file: &WimFile, part: ShortWriter) -> io::Result<()> {
        assert_eq!(part.bytes.len() as u64, file.size_bytes);
        self.events.push("finish");
        if part.fault == Fault::Finish {
            return Err(io::Error::other("finish"));
        }
        self.bytes.push(part.bytes);
        Ok(())
    }

    fn publish(&mut self) -> io::Result<()> {
        self.events.push("publish");
        if matches!(self.fault, Fault::Publish | Fault::Cleanup) {
            return Err(io::Error::other("publish"));
        }
        Ok(())
    }

    fn abandon(&mut self) -> io::Result<()> {
        self.events.push("abandon");
        self.bytes.clear();
        if self.fault == Fault::Cleanup {
            return Err(io::Error::other("cleanup"));
        }
        Ok(())
    }
}

#[derive(Default)]
struct Watch {
    events: Vec<MediaProgress>,
    stop: Option<MediaPhase>,
}

impl MediaObserver for Watch {
    fn progress(&mut self, event: MediaProgress) {
        self.events.push(event);
    }

    fn cancelled(&self) -> bool {
        self.events.last().is_some_and(|p| {
            Some(p.phase) == self.stop && (p.phase != MediaPhase::Writing || p.bytes >= 230)
        })
    }
}

#[test]
fn unreferenced_metadata_keeps_its_record_but_has_no_image_number() {
    let mut input = wim(&[(2, 4), (2, 8), (0, 20)]);
    let table = number(&input, 56, 8) as usize;
    input[table + 26..table + 30].fill(0);
    input[44] = 1;
    input.copy_within(table + 50..table + 74, 96);
    input[120] = 1;

    for (limit, parts) in [(398, 1), (328, 2)] {
        let mut source = Cursor::new(&input);
        let plan = plan_wim_output(&mut source, limit, GUID).unwrap();
        let mut sink = Memory::default();
        let written = write_wim_split(&mut source, limit, GUID, &mut sink, &mut ()).unwrap();
        assert_eq!(written, plan);
        assert_eq!(sink.bytes.len(), parts);
        let first = &sink.bytes[0];
        let lookup = number(first, 56, 8) as usize;
        assert_eq!(number(first, 44, 4), 1);
        assert_eq!(number(first, lookup + 26, 4), 0);
        assert_eq!(number(first, lookup + 76, 4), 4);
        if parts == 1 {
            assert_eq!(number(first, 104, 8), 232);
            assert_eq!(number(first, 120, 4), 1);
            assert_eq!(&first[96..120], &first[lookup + 50..lookup + 74]);
        } else {
            assert_eq!(first[96..124], [0; 28]);
        }
    }

    input.copy_within(table..table + 24, 96);
    let mut source = Cursor::new(&input);
    assert!(plan_wim_output(&mut source, 398, GUID).is_err());
    input[96..124].fill(0);
    input[44] = 2;
    assert!(plan_wim_output(&mut Cursor::new(input), 398, GUID).is_err());
}

#[test]
fn zero_reference_and_digest_changes_after_planning_abort_the_set() {
    struct Changing {
        data: Cursor<Vec<u8>>,
        change: usize,
    }
    impl Seek for Changing {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.data.seek(pos)
        }
    }
    impl Read for Changing {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            // The first payload read happens after planning, before lookup serialization.
            if self.data.position() == 208 {
                self.data.get_mut()[self.change] ^= 1;
            }
            self.data.read(bytes)
        }
    }
    let mut input = wim(&[(2, 4), (2, 8), (0, 20)]);
    let table = number(&input, 56, 8) as usize;
    input[table + 26..table + 30].fill(0);
    input[44] = 1;
    input.copy_within(table + 50..table + 74, 96);
    input[120] = 1;
    for change in [table + 26, table + 50 + 30, table + 100 + 49] {
        let mut source = Changing {
            data: Cursor::new(input.clone()),
            change,
        };
        source.data.set_position(17);
        let mut sink = Memory::default();
        let error = write_wim_split(&mut source, 328, GUID, &mut sink, &mut ()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(source.data.position(), 17);
        assert_eq!(sink.events.last(), Some(&"abandon"));
        assert!(sink.bytes.is_empty());
    }
}

#[test]
fn xpress_retains_stored_bytes_and_rejects_unsupported_compression() {
    let mut input = wim(&[(6, 9), (4, 22)]);
    input[16..20].copy_from_slice(&0x20002u32.to_le_bytes());
    let mut sink = Memory::default();
    write_wim_split(&mut Cursor::new(&input), 288, GUID, &mut sink, &mut ()).unwrap();
    assert_eq!(sink.bytes.len(), 2);
    for (index, bytes) in sink.bytes.iter().enumerate() {
        assert_eq!(number(bytes, 16, 4), 0x2000a);
        assert_eq!(&bytes[24..40], &GUID);
        assert_eq!(number(bytes, 40, 2), index as u64 + 1);
        let table = number(bytes, 56, 8) as usize;
        assert_eq!(number(bytes, table + 24, 2), index as u64 + 1);
        let expected = if index == 0 {
            &input[208..217]
        } else {
            &input[217..239]
        };
        assert_eq!(&bytes[208..table], expected);
    }
    input[16..20].copy_from_slice(&0x80002u32.to_le_bytes());
    reject_preflight(input, 288);
}

#[test]
fn golden_relocation_and_hard_limits() {
    let mut original = wim(&[(0, 20), (2, 10)]);
    original[96] = 10;
    original[103] = 2;
    original[104] = 228;
    original[112] = 10;
    original[120] = 1;
    for (limit, lengths) in [
        (347, &[346][..]),
        (346, &[346][..]),
        (345, &[276, 286][..]),
        (287, &[276, 286][..]),
        (286, &[276, 286][..]),
    ] {
        let mut source = Cursor::new(&original);
        source.set_position(17);
        let mut sink = Memory::default();
        let mut watch = Watch::default();
        let expected = plan_wim_output(&mut source, limit, GUID).unwrap();
        let manifest = write_wim_split(&mut source, limit, GUID, &mut sink, &mut watch).unwrap();
        assert_eq!(source.position(), 17);
        assert_eq!(manifest, expected);
        assert_eq!(manifest.total_bytes, lengths.iter().sum::<u64>());
        assert_eq!(manifest.parts.len(), lengths.len());
        assert_eq!(sink.bytes.len(), lengths.len());
        assert_eq!(sink.events.last(), Some(&"publish"));
        let events = &watch.events;
        assert_eq!(events[0].phase, MediaPhase::Planning);
        assert_eq!(events[events.len() - 2].phase, MediaPhase::Finalizing);
        assert_eq!(events.last().unwrap().phase, MediaPhase::Published);
        assert_eq!(events.last().unwrap().bytes, manifest.total_bytes);
        assert!(events.windows(2).all(|w| w[0].bytes <= w[1].bytes));
        for (index, (&len, data)) in lengths.iter().zip(&sink.bytes).enumerate() {
            let file = &manifest.parts[index];
            assert_eq!(file.name, ["install.swm", "install2.swm"][index]);
            assert_eq!(file.part_number as usize, index + 1);
            assert_eq!(file.size_bytes, len);
            assert_eq!(data.len() as u64, len);
            assert_eq!(&data[24..40], &GUID);
            assert_eq!(number(data, 40, 2), index as u64 + 1);
            assert_eq!(number(data, 42, 2), lengths.len() as u64);
            assert_eq!(number(data, 44, 4), 1);
            assert_eq!(number(data, 80, 8), len - 8);
            assert_eq!(&data[data.len() - 8..], b"xml-data");
            assert_eq!(data[124..208], [0; 84]);
            if lengths.len() == 1 {
                assert_eq!(number(data, 104, 8), 228);
                assert_eq!(number(data, 120, 4), 1);
                assert_eq!(number(data, 56, 8), 238);
                assert_eq!(number(data, 246, 8), 228);
                assert_eq!(number(data, 296, 8), 208);
                assert_eq!(&data[238 + 26..288], &original[296 + 26..346]);
                assert_eq!(&data[288 + 26..338], &original[246 + 26..296]);
            } else {
                assert_eq!(number(data, 16, 4), 8);
                assert_eq!(data[96..124], [0; 28]);
                let table = data.len() - 58;
                assert_eq!(number(data, 56, 8), table as u64);
                assert_eq!(number(data, table + 8, 8), 208);
                assert_eq!(number(data, table + 24, 2), index as u64 + 1);
                assert_eq!(data[208], b'b' - index as u8);
            }
        }
        if lengths.len() == 2 {
            let mut golden = vec![0; 276];
            golden[..16].copy_from_slice(b"MSWIM\0\0\0\xd0\0\0\0\0\r\x01\0");
            golden[16] = 8;
            golden[24..40].copy_from_slice(&GUID);
            golden[40..45].copy_from_slice(&[1, 0, 2, 0, 1]);
            golden[48] = 50;
            golden[55] = 2;
            golden[56] = 218;
            golden[64] = 50;
            golden[72] = 8;
            golden[79..82].copy_from_slice(&[2, 12, 1]);
            golden[88] = 8;
            golden[208..218].fill(b'b');
            golden[218] = 10;
            golden[225..227].copy_from_slice(&[2, 208]);
            golden[234] = 10;
            golden[242] = 1;
            golden[244] = 4;
            golden[248..268].fill(0x22);
            golden[268..].copy_from_slice(b"xml-data");
            assert_eq!(sink.bytes[0], golden);
        }
    }
}

#[test]
fn mixed_resource_order_multiple_images_and_integrity_drop() {
    let mut bytes = wim(&[(0, 40), (6, 9), (4, 50), (2, 7), (0, 80)]);
    let at = bytes.len() as u64;
    bytes[124] = 32;
    bytes[132..140].copy_from_slice(&at.to_le_bytes());
    bytes[140] = 32;
    bytes.extend_from_slice(&[32, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0]);
    bytes.extend_from_slice(&[0xdf; 20]);
    let mut source = Cursor::new(bytes);
    for limit in [400, 652] {
        let mut sink = Memory::default();
        write_wim_split(&mut source, limit, GUID, &mut sink, &mut ()).unwrap();
        let first = &sink.bytes[0];
        assert_eq!(number(first, 44, 4), 2);
        assert_eq!(number(first, 20, 4), 32768);
        assert_eq!(first[124..148], [0; 24]);
        let table = number(first, 56, 8) as usize;
        if limit == 400 {
            assert_eq!(sink.bytes.len(), 4);
            assert_eq!(number(first, 16, 4), 0x4008a);
            assert_eq!(&first[208..224], b"bbbbbbbbbddddddd");
            assert_eq!(sink.bytes[3][208..288], [b'e'; 80]);
        } else {
            assert_eq!(sink.bytes.len(), 1);
            assert_eq!(&first[208..258], &[b'c'; 50]);
            assert_eq!(&first[258..298], &[b'a'; 40]);
            assert_eq!(number(first, table + 16, 8), 18);
            for (i, id) in [1, 3, 2, 0, 4].into_iter().enumerate() {
                let offset = table + i * 50;
                assert_eq!(number(first, offset + 26, 4), 3 + id);
                assert_eq!(first[offset + 30..offset + 50], [0x21 + id as u8; 20]);
            }
        }
    }
}

#[test]
fn absent_descriptors_and_split_inside_each_section() {
    let mut empty = wim(&[]);
    empty[72..96].fill(0);
    empty.truncate(208);
    let mut out = Memory::default();
    write_wim_split(&mut Cursor::new(empty), 208, GUID, &mut out, &mut ()).unwrap();
    assert_eq!(out.bytes[0][48..], [0; 160]);

    let input = wim(&[(2, 10), (0, 20)]);
    let mut direct = Memory::default();
    write_wim_split(&mut Cursor::new(&input), 300, GUID, &mut direct, &mut ()).unwrap();
    for cut in [59, 212, 240, 315] {
        let extents = IsoFileExtents {
            size_bytes: 346,
            extents: [(400, cut), (0, 346 - cut)]
                .into_iter()
                .map(|(offset_bytes, size_bytes)| IsoEntry {
                    name: "INSTALL.WIM".into(),
                    is_dir: false,
                    offset_bytes,
                    size_bytes,
                })
                .collect(),
        };
        let mut iso = vec![0xee; 400 + cut as usize];
        iso[400..].copy_from_slice(&input[..cut as usize]);
        iso[..346 - cut as usize].copy_from_slice(&input[cut as usize..]);
        let mut physical = Cursor::new(iso);
        let mut logical = extents.reader(&mut physical).unwrap();
        let mut sink = Memory::default();
        write_wim_split(&mut logical, 300, GUID, &mut sink, &mut ()).unwrap();
        assert_eq!(sink.bytes, direct.bytes);
    }
}

#[test]
fn rejects_before_staging() {
    let original = wim(&[(0, 20), (2, 10)]);
    let reject = |data, limit, guid| {
        let mut source = Cursor::new(data);
        source.set_position(17);
        let mut sink = Memory::default();
        assert!(write_wim_split(&mut source, limit, guid, &mut sink, &mut ()).is_err());
        assert!(sink.events.is_empty());
        assert_eq!(source.position(), 17);
    };
    for (at, value) in [
        (12, 1),
        (16, 8),
        (16, 64),
        (16, 2),
        (42, 2),
        (44, 2),
        (79, 8),
        (120, 1),
        (148, 1),
        (207, 1),
        (253, 16),
        (254, 240),
        (270, 2),
        (304, 208),
    ] {
        let mut bad = original.clone();
        bad[at] = value;
        reject(bad, 346, GUID);
    }
    let mut overflow = original.clone();
    overflow[254..262].fill(0xff);
    reject(overflow, 346, GUID);
    reject(original.clone(), 285, GUID);
    reject(original.clone(), 346, [0; 16]);
    reject(original, 346, [255; 16]);
    reject(wim(&[(2, 20), (2, 10)]), 345, GUID);
}

#[test]
fn late_io_and_cancellation_abandon_without_success() {
    for fault in [
        Fault::Zero,
        Fault::Flush,
        Fault::Finish,
        Fault::Open,
        Fault::Publish,
        Fault::Cleanup,
    ] {
        let mut sink = Memory {
            fault,
            ..Memory::default()
        };
        let mut source = Cursor::new(wim(&[(0, 20), (2, 10)]));
        source.set_position(23);
        let mut watch = Watch::default();
        let err = write_wim_split(&mut source, 286, GUID, &mut sink, &mut watch).unwrap_err();
        assert_eq!(source.position(), 23);
        assert_eq!(&sink.events[..3], ["stage", "finish", "stage"]);
        assert_eq!(sink.events.last(), Some(&"abandon"));
        assert!(sink.bytes.is_empty());
        assert!(
            !watch
                .events
                .iter()
                .any(|p| p.phase == MediaPhase::Published)
        );
        if fault == Fault::Zero {
            assert_eq!(err.kind(), ErrorKind::WriteZero);
        }
        if fault == Fault::Cleanup {
            assert!(err.to_string().contains("publish") && err.to_string().contains("cleanup"));
        }
    }
    for phase in [
        MediaPhase::Planning,
        MediaPhase::Writing,
        MediaPhase::Finalizing,
    ] {
        let mut source = Cursor::new(wim(&[(0, 20), (2, 10)]));
        let mut sink = Memory::default();
        let mut watch = Watch {
            events: Vec::new(),
            stop: Some(phase),
        };
        let err = write_wim_split(&mut source, 286, GUID, &mut sink, &mut watch).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Interrupted);
        assert!(!sink.events.contains(&"publish"));
        if phase == MediaPhase::Planning {
            assert!(sink.events.is_empty());
        } else {
            assert_eq!(sink.events.last(), Some(&"abandon"));
        }
    }
}

struct Reader {
    input: Cursor<Vec<u8>>,
    interrupts: usize,
    stop_at: u64,
    bad_seek: Option<u64>,
}

impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.interrupts > 0 {
            self.interrupts -= 1;
            return Err(ErrorKind::Interrupted.into());
        }
        if self.input.position() == self.stop_at {
            return Ok(0);
        }
        let len = buffer.len().min(1);
        self.input.read(&mut buffer[..len])
    }
}

impl Seek for Reader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        if let SeekFrom::Start(n) = from
            && self.bad_seek == Some(n)
        {
            return Err(io::Error::other("failed seek"));
        }
        self.input.seek(from)
    }
}

#[test]
fn short_reads_eof_bad_seek_and_failed_restore() {
    for (stop_at, bad_seek) in [(999, None), (212, None), (999, Some(208)), (999, Some(17))] {
        let mut reader = Reader {
            input: Cursor::new(wim(&[(0, 20), (2, 10)])),
            interrupts: 3,
            stop_at,
            bad_seek,
        };
        reader.input.set_position(17);
        let mut sink = Memory::default();
        let result = write_wim_split(&mut reader, 286, GUID, &mut sink, &mut ());
        if bad_seek == Some(17) {
            assert!(result.unwrap_err().to_string().contains("restor"));
            assert!(sink.events.is_empty());
        } else {
            assert_eq!(reader.input.position(), 17);
            if bad_seek.is_some() || stop_at == 212 {
                assert!(result.is_err());
                assert_eq!(sink.events.last(), Some(&"abandon"));
            } else {
                assert_eq!(result.unwrap().total_bytes, 562);
            }
        }
    }
}

#[test]
fn directory_is_new_or_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("parts");
    let mut source = Cursor::new(wim(&[(0, 20), (2, 10)]));
    let mut sink = WimDirectory::new(&output);
    write_wim_split(&mut source, 286, GUID, &mut sink, &mut ()).unwrap();
    assert_eq!(fs::read_dir(&output).unwrap().count(), 2);
    let path = output.join("install2.swm");
    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.len(), 286);
    let mut other = WimDirectory::new(&output);
    assert!(write_wim_split(&mut source, 286, GUID, &mut other, &mut ()).is_err());
    assert_eq!(fs::read(path).unwrap(), bytes);
    let cancelled = temp.path().join("cancelled");
    let mut sink = WimDirectory::new(&cancelled);
    let mut watch = Watch {
        events: Vec::new(),
        stop: Some(MediaPhase::Finalizing),
    };
    assert!(write_wim_split(&mut source, 286, GUID, &mut sink, &mut watch).is_err());
    assert!(!cancelled.try_exists().unwrap());
}

struct Stop(std::path::PathBuf);

impl MediaObserver for Stop {
    fn cancelled(&self) -> bool {
        self.0.try_exists().unwrap()
    }
}

#[test]
fn staging_rejects_a_noncanonical_part_name_before_creating_the_directory() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("parts");
    for name in ["install1.swm", "install00.swm", "install2.swm"] {
        let mut sink = WimDirectory::new(&output);
        let bad = WimFile {
            name: name.into(),
            part_number: 1,
            size_bytes: 286,
        };
        assert_eq!(sink.stage(&bad).unwrap_err().kind(), ErrorKind::InvalidData);
        assert!(!output.try_exists().unwrap());
    }
}

#[test]
fn same_length_staged_part_corruption_prevents_publication() {
    struct Corrupt {
        part: std::path::PathBuf,
        offset: u64,
        phase: MediaPhase,
    }
    impl MediaObserver for Corrupt {
        fn progress(&mut self, event: MediaProgress) {
            assert_ne!(event.phase, MediaPhase::Published);
            if event.phase == self.phase && Some(event.bytes) == event.total {
                let mut file = fs::OpenOptions::new().write(true).open(&self.part).unwrap();
                file.seek(SeekFrom::Start(self.offset)).unwrap();
                file.write_all(&[0xff]).unwrap();
            }
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("parts");
    for phase in [MediaPhase::Writing, MediaPhase::Finalizing] {
        for offset in [24, 40, 42, 56, 148, 228 + 24, 228 + 49] {
            let mut sink = WimDirectory::new(&output);
            let mut corrupt = Corrupt {
                part: output.join("install2.swm.partial"),
                offset,
                phase,
            };
            let mut source = Cursor::new(wim(&[(2, 10), (0, 20)]));
            let error =
                write_wim_split(&mut source, 286, GUID, &mut sink, &mut corrupt).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert!(!output.try_exists().unwrap());
        }
    }
}

fn mutate_during_first_lookup(mutate: impl Fn(&std::path::Path)) -> io::Error {
    struct MutateLate<F> {
        sibling: std::path::PathBuf,
        mutate: F,
        polls: std::cell::Cell<usize>,
    }

    impl<F: Fn(&std::path::Path)> MediaObserver for MutateLate<F> {
        fn cancelled(&self) -> bool {
            if self.sibling.try_exists().unwrap() {
                // The first part has a loop poll, a sibling lookup poll, then
                // its own lookup poll after the sibling passed validation.
                self.polls.set(self.polls.get() + 1);
                if self.polls.get() == 3 {
                    (self.mutate)(self.sibling.parent().unwrap());
                }
            }
            false
        }

        fn progress(&mut self, event: MediaProgress) {
            assert_ne!(event.phase, MediaPhase::Published);
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("parts");
    let mut observer = MutateLate {
        sibling: output.join("install2.swm"),
        mutate,
        polls: std::cell::Cell::new(0),
    };
    let mut sink = WimDirectory::new(&output);
    let mut source = Cursor::new(wim(&[(2, 10), (0, 20)]));
    let error = write_wim_split(&mut source, 286, GUID, &mut sink, &mut observer).unwrap_err();
    assert!(observer.polls.get() >= 3);
    assert!(!output.try_exists().unwrap());
    error
}

#[test]
fn moving_a_checked_sibling_during_first_part_validation_blocks_publication() {
    let temp = tempfile::tempdir().unwrap();
    let moved = temp.path().join("outside.swm");
    let error = mutate_during_first_lookup(|dir| {
        fs::rename(dir.join("install2.swm"), &moved).unwrap();
    });
    assert!(error.to_string().contains("uncertain"));
    assert_eq!(fs::metadata(&moved).unwrap().len(), 286);
}

#[test]
fn overwriting_a_checked_sibling_during_first_part_validation_blocks_publication() {
    let error = mutate_during_first_lookup(|dir| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(dir.join("install2.swm"))
            .unwrap();
        file.write_all(b"BROKEN!!").unwrap();
        assert_eq!(file.metadata().unwrap().len(), 286);
    });
    assert_eq!(error.kind(), ErrorKind::InvalidData);
}

#[test]
fn overwriting_first_header_during_its_lookup_blocks_publication() {
    let error = mutate_during_first_lookup(|dir| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(dir.join("install.swm.partial"))
            .unwrap();
        let length = file.metadata().unwrap().len();
        file.write_all(b"BROKEN!!").unwrap();
        assert_eq!(file.metadata().unwrap().len(), length);
    });
    assert_eq!(error.kind(), ErrorKind::InvalidData);
}

#[test]
fn a_missing_published_sibling_makes_cancellation_uncertain() {
    struct Move(std::path::PathBuf, std::path::PathBuf);
    impl MediaObserver for Move {
        fn cancelled(&self) -> bool {
            if self.0.try_exists().unwrap() {
                fs::rename(&self.0, &self.1).unwrap();
                return true;
            }
            false
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("parts");
    let moved = temp.path().join("outside.swm");
    let mut sink = WimDirectory::new(&output);
    let mut stop = Move(output.join("install2.swm"), moved.clone());
    let mut source = Cursor::new(wim(&[(2, 10), (0, 20)]));
    let error = write_wim_split(&mut source, 286, GUID, &mut sink, &mut stop).unwrap_err();
    assert!(error.to_string().contains("uncertain"));
    assert_ne!(error.kind(), ErrorKind::Interrupted);
    assert!(!output.try_exists().unwrap());
    assert_eq!(fs::metadata(moved).unwrap().len(), 286);
}

#[test]
fn rollback_never_unlinks_a_competitor_after_part_publication() {
    struct Rival(std::path::PathBuf);
    impl MediaObserver for Rival {
        fn cancelled(&self) -> bool {
            let second = self.0.join("install2.swm");
            if second.try_exists().unwrap() {
                fs::rename(&second, self.0.join("moved")).unwrap();
                fs::write(second, b"other final").unwrap();
                fs::write(self.0.join("install2.swm.partial"), b"other temporary").unwrap();
                return true;
            }
            false
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("parts");
    let mut sink = WimDirectory::new(&output);
    let mut rival = Rival(output.clone());
    let mut source = Cursor::new(wim(&[(2, 10), (0, 20)]));
    let error = write_wim_split(&mut source, 286, GUID, &mut sink, &mut rival).unwrap_err();
    assert!(error.to_string().contains("uncertain"));
    assert_eq!(
        fs::read(output.join("install2.swm")).unwrap(),
        b"other final"
    );
    assert_eq!(
        fs::read(output.join("install2.swm.partial")).unwrap(),
        b"other temporary"
    );
    assert!(!output.join("install.swm.partial").try_exists().unwrap());
    assert!(!output.join("install.swm").try_exists().unwrap());
}

#[test]
fn cancellation_during_directory_publication_unlinks_owned_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("parts");
    let mut sink = WimDirectory::new(&output);
    let mut stop = Stop(output.join("install2.swm"));
    let mut source = Cursor::new(wim(&[(2, 10), (0, 20)]));
    let error = write_wim_split(&mut source, 286, GUID, &mut sink, &mut stop).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    assert!(!output.try_exists().unwrap());
}

#[test]
fn cancellation_after_first_part_is_visible_preserves_complete_split() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("parts");
    let mut source = Cursor::new(wim(&[(2, 10), (0, 20)]));
    let mut expected = Memory::default();
    write_wim_split(&mut source, 286, GUID, &mut expected, &mut ()).unwrap();

    let mut sink = WimDirectory::new(&output);
    let mut stop = Stop(output.join("install.swm"));
    write_wim_split(&mut source, 286, GUID, &mut sink, &mut stop).unwrap();
    assert!(stop.cancelled());
    assert_eq!(fs::read_dir(&output).unwrap().count(), 2);
    assert_eq!(
        fs::read(output.join("install.swm")).unwrap(),
        expected.bytes[0]
    );
    assert_eq!(
        fs::read(output.join("install2.swm")).unwrap(),
        expected.bytes[1]
    );
}

#[test]
fn logical_lengths_above_four_gib_do_not_require_payload_allocations() {
    struct Virtual(Cursor<Vec<u8>>, u64);
    impl Read for Virtual {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }
    impl Seek for Virtual {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            match pos {
                SeekFrom::End(0) => self.0.seek(SeekFrom::Start(self.1)),
                _ => self.0.seek(pos),
            }
        }
    }
    let mut bytes = wim(&[(0, 1)]);
    let length = (1u64 << 32) + 7;
    let table = bytes.len() - 50;
    bytes[table..table + 8].copy_from_slice(&length.to_le_bytes());
    bytes[table + 8..table + 16].copy_from_slice(&1024u64.to_le_bytes());
    bytes[table + 16..table + 24].copy_from_slice(&length.to_le_bytes());
    let mut source = Virtual(Cursor::new(bytes), 1024 + length);
    let required = 208 + 8 + length + 50;
    assert!(plan_wim_output(&mut source, required - 1, GUID).is_err());
    let manifest = plan_wim_output(&mut source, required, GUID).unwrap();
    assert_eq!(manifest.total_bytes, required);
    assert_eq!(source.stream_position().unwrap(), 0);
}

fn five_chunk_wim() -> (Vec<u8>, Vec<u8>) {
    // Four full 32 KiB chunks and a partial fifth. Offsets exclude the table;
    // the synthetic payload tests stored layout only, not LZX decoding.
    let mut stored = Vec::new();
    for end in [15_000u32, 32_000, 49_000, 66_000] {
        stored.extend_from_slice(&end.to_le_bytes());
    }
    stored.extend((0..68_000).map(|i| (i % 251) as u8));
    let mut bytes = wim(&[(6, 5), (0, 4), (2, 3), (4, stored.len())]);
    bytes[220..220 + stored.len()].copy_from_slice(&stored);

    // The physically first resource is the second image in source lookup order.
    let table = bytes.len() - 4 * 50;
    bytes.copy_within(table..table + 24, 96);
    bytes[120] = 2;
    bytes[table..table + 150].rotate_left(50);
    (bytes, stored)
}

fn reject_preflight(bytes: Vec<u8>, limit: u64) {
    let mut source = Cursor::new(bytes);
    source.set_position(17);
    let err = plan_wim_output(&mut source, limit, GUID).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert_eq!(source.position(), 17);
    let mut sink = Memory::default();
    let err = write_wim_split(&mut source, limit, GUID, &mut sink, &mut ()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert!(sink.events.is_empty());
    assert_eq!(source.position(), 17);
}

#[test]
fn absent_header_resources_must_have_empty_descriptors() {
    let mut bytes = wim(&[]);
    bytes[72..96].fill(0);
    bytes.truncate(208);
    for at in [55, 56, 79, 80, 103, 104, 131, 132] {
        let mut bad = bytes.clone();
        bad[at] = 2;
        reject_preflight(bad, 208);
    }
}

#[test]
fn malformed_chunk_offsets_fail_before_staging() {
    let (bytes, _) = five_chunk_wim();
    for (index, end) in [
        (0, 0u32),
        (1, 47_769),
        (1, 15_000),
        (1, 14_999),
        (3, 68_000),
        (3, 68_001),
        (3, 63_039),
    ] {
        let mut bad = bytes.clone();
        let at = 220 + index * 4;
        bad[at..at + 4].copy_from_slice(&end.to_le_bytes());
        reject_preflight(bad, 68_282);
    }
}

#[test]
fn compressed_xml_offsets_exclude_the_table() {
    let mut bytes = wim(&[(4, 5)]);
    bytes[79] = 6;
    bytes[88..96].copy_from_slice(&32_769u64.to_le_bytes());
    let xml = number(&bytes, 80, 8) as usize;
    bytes[xml..xml + 4].copy_from_slice(&3u32.to_le_bytes());
    let mut sink = Memory::default();
    write_wim_split(&mut Cursor::new(&bytes), 300, GUID, &mut sink, &mut ()).unwrap();
    assert!(sink.bytes[0].ends_with(&bytes[xml..xml + 8]));
    bytes[xml] = 4;
    reject_preflight(bytes, 300);
}

#[test]
fn wide_chunk_offsets_span_multiple_reads() {
    let mut bytes = wim(&[(4, 2048 * 8 + 2049)]);
    bytes[20..24].copy_from_slice(&2_097_152u32.to_le_bytes());
    let table = bytes.len() - 50;
    bytes[table + 16..table + 24].copy_from_slice(&((1u64 << 32) + 1).to_le_bytes());
    for (i, entry) in bytes[208..208 + 2048 * 8].chunks_exact_mut(8).enumerate() {
        entry.copy_from_slice(&(i as u64 + 1).to_le_bytes());
    }
    plan_wim_output(&mut Cursor::new(&bytes), 20_000, GUID).unwrap();
    bytes[208 + 2047 * 8 + 4] = 1;
    reject_preflight(bytes, 20_000);
}

#[test]
fn stored_chunks_cross_the_stream_buffer_and_second_boot_image_relocates() {
    fn check_lookup(data: &[u8], part: u64, table: usize, entries: &[(u8, u64)]) {
        assert_eq!(number(data, 44, 4), 2);
        assert_eq!(number(data, 48, 7), 50 * entries.len() as u64);
        assert_eq!(number(data, 56, 8), table as u64);
        assert_eq!(data.len(), table + 50 * entries.len() + 8);
        let descriptors = [(6, 5, 10), (0, 4, 4), (2, 3, 3), (4, 68_016, 136_032)];
        for (i, &(id, offset)) in entries.iter().enumerate() {
            let at = table + 50 * i;
            let (flags, stored, original) = descriptors[usize::from(id)];
            assert_eq!(number(data, at, 7), stored);
            assert_eq!(data[at + 7], flags);
            assert_eq!(number(data, at + 8, 8), offset);
            assert_eq!(number(data, at + 16, 8), original);
            assert_eq!(number(data, at + 24, 2), part);
            assert_eq!(number(data, at + 26, 4), 3 + u64::from(id));
            assert_eq!(data[at + 30..at + 50], [0x21 + id; 20]);
        }
    }

    let (bytes, stored) = five_chunk_wim();
    let write = |limit| {
        let mut sink = Memory::default();
        write_wim_split(&mut Cursor::new(&bytes), limit, GUID, &mut sink, &mut ()).unwrap();
        sink.bytes
    };
    let single = write(68_444);
    let split = write(68_282);
    assert_eq!(single.len(), 1);
    assert_eq!(split.len(), 2);
    for data in [&single[0], &split[1]] {
        assert_eq!(number(data, 20, 4), 32_768);
        assert_eq!(&data[208..224], &stored[..16]);
        assert_eq!(&data[224..68_224], &stored[16..]);
    }

    let one = &single[0];
    assert_eq!(&one[68_224..68_236], b"bbbbcccaaaaa");
    assert_eq!(number(one, 96, 7), 5);
    assert_eq!(one[103], 6);
    assert_eq!(number(one, 104, 8), 68_231);
    assert_eq!(number(one, 112, 8), 10);
    assert_eq!(number(one, 120, 4), 2);
    check_lookup(
        one,
        1,
        68_236,
        &[(2, 68_228), (0, 68_231), (3, 208), (1, 68_224)],
    );

    for data in &split {
        assert_eq!(data[96..124], [0; 28]);
    }
    assert_eq!(&split[0][208..220], b"bbbbcccaaaaa");
    check_lookup(&split[0], 1, 220, &[(2, 212), (0, 215), (1, 208)]);
    check_lookup(&split[1], 2, 68_224, &[(3, 208)]);
}
