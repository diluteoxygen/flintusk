use std::fs::File;
use std::io::{self, Error, ErrorKind, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use flintusk_image::{IsoLayout, MediaPhase, MediaProgress, check_empty_media_file, detect_iso};
use flintusk_platform::RawDevice;

const CHUNK: usize = 4 << 20;

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Uncompressed length, when known.
    pub expected_bytes: Option<u64>,
    /// Number of reusable buffers, including the one being consumed.
    pub queue_depth: usize,
    /// Required address and transfer alignment. The last transfer is zero padded.
    pub alignment: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            expected_bytes: None,
            queue_depth: 4,
            alignment: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Writing,
    Verifying,
}

impl From<Phase> for MediaPhase {
    fn from(phase: Phase) -> Self {
        match phase {
            Phase::Writing => Self::Writing,
            Phase::Verifying => Self::Verifying,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub phase: Phase,
    pub bytes: u64,
    pub total: Option<u64>,
    pub eta: Option<Duration>,
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::new(ErrorKind::Interrupted, "cancelled"));
    }
    Ok(())
}

struct Buffer {
    data: Vec<u8>,
    offset: usize,
}

impl Buffer {
    fn new(alignment: usize) -> Self {
        let data = vec![0; CHUNK + alignment - 1];
        let offset = data.as_ptr().align_offset(alignment);
        Self { data, offset }
    }

    fn bytes(&mut self) -> &mut [u8] {
        &mut self.data[self.offset..][..CHUNK]
    }
}

fn fill(
    reader: &mut impl Read,
    buf: &mut [u8],
    alignment: usize,
    cancel: &AtomicBool,
) -> io::Result<usize> {
    let mut used = 0;
    while used < buf.len() {
        check_cancel(cancel)?;
        match reader.read(&mut buf[used..]) {
            Ok(0) => break,
            Ok(n) if n.is_multiple_of(alignment) => used += n,
            Ok(_) => return Err(Error::other("unaligned short read")),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(used)
}

// Hash on the source side during writes and the sink side during read-back,
// so both phases can overlap device I/O with hashing.
fn pump(
    mut reader: impl Read + Send,
    options: Options,
    phase: Phase,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(Progress),
    mut consume: impl FnMut(&[u8], u64) -> io::Result<()>,
) -> io::Result<(u64, blake3::Hash)> {
    let start = Instant::now();
    let (recycle, free) = mpsc::channel();
    let (send, ready) = mpsc::channel();
    for _ in 0..options.queue_depth {
        recycle.send(Buffer::new(options.alignment)).unwrap();
    }
    std::thread::scope(move |scope| {
        let producer = scope.spawn(move || -> io::Result<_> {
            let mut hash = blake3::Hasher::new();
            for mut buffer in free {
                let bytes = buffer.bytes();
                let alignment = if phase == Phase::Writing {
                    1
                } else {
                    options.alignment
                };
                let n = fill(&mut reader, bytes, alignment, cancel)?;
                if n == 0 {
                    break;
                }
                let padded = n.next_multiple_of(options.alignment);
                bytes[n..padded].fill(0);
                if phase == Phase::Writing {
                    hash.update_rayon(&bytes[..padded]);
                }
                if send.send((buffer, n, padded)).is_err() {
                    break;
                }
            }
            Ok(hash.finalize())
        });
        let mut hash = blake3::Hasher::new();
        let mut count = 0u64;
        let total = options.expected_bytes;
        for (mut buffer, n, padded) in ready {
            check_cancel(cancel)?;
            let bytes = &buffer.bytes()[..padded];
            if phase == Phase::Writing {
                if total.is_some_and(|len| count + n as u64 > len) {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "image longer than expected",
                    ));
                }
                consume(bytes, count)?;
            } else {
                hash.update_rayon(bytes);
            }
            let _ = recycle.send(buffer);
            count += n as u64;
            let bytes = count.min(total.unwrap_or(count));
            let event = MediaProgress {
                phase: phase.into(),
                bytes,
                total,
            };
            progress(Progress {
                phase,
                bytes,
                total,
                eta: event.eta(start.elapsed()),
            });
            check_cancel(cancel)?;
        }
        let source_hash = producer.join().unwrap()?;
        let (expected, digest) = match phase {
            Phase::Writing => (total, source_hash),
            Phase::Verifying => (
                total.map(|n| n.next_multiple_of(options.alignment as u64)),
                hash.finalize(),
            ),
        };
        if count == 0 || expected.is_some_and(|n| n != count) {
            return Err(Error::new(
                ErrorKind::UnexpectedEof,
                "empty or incomplete image",
            ));
        }
        Ok((count, digest))
    })
}

/// Write to an already authorized target, sync, then verify the entire transfer.
/// Returns the image length excluding padding. Errors can leave a partial image.
pub fn write_image(
    source: impl Read + Send,
    target: &mut dyn RawDevice,
    options: Options,
    cancel: &AtomicBool,
    progress: impl FnMut(Progress),
) -> io::Result<u64> {
    if let Some(reason) = target.device().refusal() {
        return Err(Error::new(ErrorKind::PermissionDenied, reason.to_string()));
    }
    let capacity = target.device().size_bytes;
    write_and_verify(
        source,
        target,
        capacity,
        |t| t.sync_all(),
        options,
        cancel,
        progress,
    )
}

/// Copy only a detected isohybrid into an empty, exclusively owned regular
/// staging file, sync and verify it. The source must stay stable and distinct.
/// Restores the source cursor. Discard the staging file on every error.
pub fn copy_hybrid_image<R: Read + Seek + Send>(
    source: &mut R,
    target: &mut File,
    cancel: &AtomicBool,
    progress: impl FnMut(Progress),
) -> io::Result<u64> {
    check_cancel(cancel)?;
    check_empty_media_file(target)?;
    let position = source.stream_position()?;
    let result = (|| {
        if detect_iso(source)? != IsoLayout::Hybrid {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "expected an isohybrid image",
            ));
        }
        let length = source.seek(SeekFrom::End(0))?;
        source.rewind()?;
        let options = Options {
            expected_bytes: Some(length),
            ..Options::default()
        };
        write_and_verify(
            &mut *source,
            target,
            length,
            File::sync_all,
            options,
            cancel,
            progress,
        )
    })();
    if let Err(error) = source.seek(SeekFrom::Start(position)) {
        let previous = result.err().map(|e| format!("{e}; ")).unwrap_or_default();
        return Err(Error::new(
            error.kind(),
            format!("{previous}failed to restore isohybrid input: {error}"),
        ));
    }
    result
}

fn write_and_verify<T: Read + Write + Seek + Send + ?Sized>(
    source: impl Read + Send,
    target: &mut T,
    capacity: u64,
    sync: impl FnOnce(&T) -> io::Result<()>,
    options: Options,
    cancel: &AtomicBool,
    mut progress: impl FnMut(Progress),
) -> io::Result<u64> {
    let alignment = options.alignment;
    if !alignment.is_power_of_two() || alignment > CHUNK || !(1..=16).contains(&options.queue_depth)
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid alignment or queue depth",
        ));
    }
    let limit = capacity - capacity % alignment as u64;
    if options.expected_bytes.is_some_and(|n| n == 0 || n > limit) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "image does not fit target",
        ));
    }
    check_cancel(cancel)?;
    target.rewind()?;
    let (len, digest) = pump(
        source,
        options,
        Phase::Writing,
        cancel,
        &mut progress,
        |bytes, pos| {
            if bytes.len() as u64 > limit - pos {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "image exceeds capacity",
                ));
            }
            let mut remaining = bytes;
            while !remaining.is_empty() {
                check_cancel(cancel)?;
                match target.write(remaining) {
                    Ok(0) => return Err(ErrorKind::WriteZero.into()),
                    Ok(n) if n.is_multiple_of(alignment) => remaining = &remaining[n..],
                    Ok(_) => return Err(Error::other("unaligned short write")),
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        },
    )?;
    sync(target)?;
    check_cancel(cancel)?;
    target.rewind()?;
    let padded = len.next_multiple_of(alignment as u64);
    let (_, actual) = pump(
        target.take(padded),
        Options {
            expected_bytes: Some(len),
            ..options
        },
        Phase::Verifying,
        cancel,
        &mut progress,
        |_, _| Ok(()),
    )?;
    if actual != digest {
        return Err(Error::new(ErrorKind::InvalidData, "verification failed"));
    }
    Ok(len)
}
