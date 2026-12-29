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
    /// Logical image bytes processed, excluding padding. Not a verification verdict.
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

fn retry<T>(cancel: &AtomicBool, mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    // A disconnected backend must not be able to spin the pipeline forever.
    let mut retries = 64;
    loop {
        check_cancel(cancel)?;
        match operation() {
            Err(error) if error.kind() == ErrorKind::Interrupted && retries > 0 => retries -= 1,
            result => return result,
        }
    }
}

fn rewind<T: Seek + ?Sized>(target: &mut T, cancel: &AtomicBool) -> io::Result<()> {
    if retry(cancel, || target.seek(SeekFrom::Start(0)))? != 0 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "failed to seek to start",
        ));
    }
    Ok(())
}

fn padded_size(len: u64, alignment: usize) -> io::Result<u64> {
    len.checked_next_multiple_of(alignment as u64)
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "image padding overflows"))
}

struct Buffer {
    data: Vec<u8>,
    offset: usize,
}

impl Buffer {
    fn new(alignment: usize) -> io::Result<Self> {
        let size = CHUNK + alignment - 1;
        let mut data = Vec::new();
        data.try_reserve_exact(size).map_err(Error::other)?;
        data.resize(size, 0u8);
        let offset = data.as_ptr().align_offset(alignment);
        Ok(Self { data, offset })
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
    stopped: &AtomicBool,
) -> io::Result<usize> {
    let mut used = 0;
    while used < buf.len() {
        let n = retry(cancel, || {
            if stopped.load(Ordering::Relaxed) {
                return Err(Error::other("consumer stopped"));
            }
            reader.read(&mut buf[used..])
        })?;
        if n == 0 {
            break;
        }
        if n > buf.len() - used {
            return Err(Error::new(ErrorKind::InvalidData, "invalid read count"));
        }
        if !n.is_multiple_of(alignment) {
            return Err(Error::other("unaligned short read"));
        }
        used += n;
    }
    Ok(used)
}

struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn produce(
    mut reader: impl Read,
    options: Options,
    phase: Phase,
    cancel: &AtomicBool,
    stopped: &AtomicBool,
    free: mpsc::Receiver<Buffer>,
    send: mpsc::SyncSender<(Buffer, usize, usize)>,
) -> io::Result<blake3::Hash> {
    let mut hash = blake3::Hasher::new();
    let mut remaining = options.expected_bytes;
    let alignment = match phase {
        Phase::Writing => 1,
        Phase::Verifying => {
            remaining = remaining
                .map(|n| padded_size(n, options.alignment))
                .transpose()?;
            options.alignment
        }
    };
    for mut buffer in free {
        // Probe one extra source byte for oversized images and decoder trailer
        // errors. Never read beyond the padded range on the device.
        let request = match (phase, remaining) {
            (Phase::Writing, Some(n)) => n.saturating_add(1),
            (Phase::Verifying, Some(n)) => n,
            (_, None) => CHUNK as u64,
        }
        .min(CHUNK as u64) as usize;
        if request == 0 {
            break;
        }
        let bytes = buffer.bytes();
        let n = fill(
            &mut reader,
            &mut bytes[..request],
            alignment,
            cancel,
            stopped,
        )?;
        check_cancel(cancel)?;
        if let Some(left) = &mut remaining {
            *left = left
                .checked_sub(n as u64)
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "image longer than expected"))?;
            if n < request && *left != 0 {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    "empty or incomplete image",
                ));
            }
        }
        if n == 0 {
            break;
        }
        // Only a final short source buffer needs padding; CHUNK is aligned.
        let padded = n.next_multiple_of(options.alignment);
        if phase == Phase::Writing {
            bytes[n..padded].fill(0);
            hash.update_rayon(&bytes[..padded]);
        }
        if send.send((buffer, n, padded)).is_err() || n < request {
            break;
        }
    }
    Ok(hash.finalize())
}

// Hash on the source side during writes and the sink side during read-back,
// so both phases can overlap device I/O with hashing.
fn pump(
    reader: impl Read + Send,
    options: Options,
    phase: Phase,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(Progress),
    mut consume: impl FnMut(&[u8], u64) -> io::Result<()>,
) -> io::Result<(u64, blake3::Hash)> {
    let start = Instant::now();
    let (recycle, free) = mpsc::sync_channel(options.queue_depth);
    let (send, ready) = mpsc::sync_channel(options.queue_depth);
    for _ in 0..options.queue_depth {
        check_cancel(cancel)?;
        recycle
            .send(Buffer::new(options.alignment)?)
            .map_err(|_| Error::other("buffer queue closed"))?;
    }
    let stopped = AtomicBool::new(false);
    let stopped = &stopped;
    std::thread::scope(move |scope| {
        let producer = std::thread::Builder::new().spawn_scoped(scope, move || {
            produce(reader, options, phase, cancel, stopped, free, send)
        })?;
        let total = options.expected_bytes;
        let consumed = (|| -> io::Result<_> {
            let _stop = StopOnDrop(stopped);
            let mut hash = blake3::Hasher::new();
            let mut count = 0u64;
            for (mut buffer, n, padded) in ready {
                check_cancel(cancel)?;
                let next = count
                    .checked_add(n as u64)
                    .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "image length overflows"))?;
                let bytes = &buffer.bytes()[..padded];
                if phase == Phase::Writing {
                    consume(bytes, count)?;
                } else {
                    hash.update_rayon(bytes);
                }
                check_cancel(cancel)?;
                count = next;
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
                let _ = recycle.send(buffer);
            }
            Ok((count, hash.finalize()))
        })();
        // Wake a reader waiting for a buffer even on consumer failure. Join
        // before propagating the first error in transfer order.
        drop(recycle);
        let produced = producer.join();
        let (count, verified) = consumed?;
        let source = produced.map_err(|_| Error::other("reader worker panicked"))??;
        check_cancel(cancel)?;
        if count == 0 {
            return Err(Error::new(
                ErrorKind::UnexpectedEof,
                "empty or incomplete image",
            ));
        }
        let digest = match phase {
            Phase::Writing => source,
            Phase::Verifying => verified,
        };
        Ok((count, digest))
    })
}

/// Write to an already authorized target, flush, sync, then verify the entire transfer.
/// Returns the image length excluding padding. Errors can leave a partial image.
pub fn write_image(
    source: impl Read + Send,
    target: &mut dyn RawDevice,
    options: Options,
    cancel: &AtomicBool,
    progress: impl FnMut(Progress),
) -> io::Result<u64> {
    write_raw(source, target, options, cancel, progress, None)
}

/// Bind the transfer to the hash of the preflight image including zero padding.
pub(crate) fn write_checked(
    source: impl Read + Send,
    target: &mut dyn RawDevice,
    options: Options,
    cancel: &AtomicBool,
    progress: impl FnMut(Progress),
    expected_hash: blake3::Hash,
) -> io::Result<u64> {
    write_raw(
        source,
        target,
        options,
        cancel,
        progress,
        Some(expected_hash),
    )
}

struct Plan {
    options: Options,
    capacity: u64,
    expected_hash: Option<blake3::Hash>,
}

fn write_raw(
    source: impl Read + Send,
    target: &mut dyn RawDevice,
    options: Options,
    cancel: &AtomicBool,
    progress: impl FnMut(Progress),
    expected_hash: Option<blake3::Hash>,
) -> io::Result<u64> {
    if let Some(reason) = target.device().refusal() {
        return Err(Error::new(ErrorKind::PermissionDenied, reason.to_string()));
    }
    let plan = Plan {
        options,
        capacity: target.device().size_bytes,
        expected_hash,
    };
    write_and_verify(source, target, plan, |t| t.sync_all(), cancel, progress)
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
        let length = retry(cancel, || source.seek(SeekFrom::End(0)))?;
        rewind(source, cancel)?;
        let plan = Plan {
            options: Options {
                expected_bytes: Some(length),
                ..Options::default()
            },
            capacity: length,
            expected_hash: None,
        };
        write_and_verify(&mut *source, target, plan, File::sync_all, cancel, progress)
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
    plan: Plan,
    sync: impl Fn(&T) -> io::Result<()>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(Progress),
) -> io::Result<u64> {
    let options = plan.options;
    let alignment = options.alignment;
    if !alignment.is_power_of_two() || alignment > CHUNK || !(1..=16).contains(&options.queue_depth)
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid alignment or queue depth",
        ));
    }
    let expected = options
        .expected_bytes
        .map(|len| padded_size(len, alignment))
        .transpose()?;
    if plan.capacity < alignment as u64
        || expected.is_some_and(|len| len == 0 || len > plan.capacity)
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "image does not fit target",
        ));
    }
    rewind(target, cancel)?;
    let (len, digest) = pump(
        source,
        options,
        Phase::Writing,
        cancel,
        &mut progress,
        |bytes, pos| {
            if pos
                .checked_add(bytes.len() as u64)
                .is_none_or(|end| end > plan.capacity)
            {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "image exceeds capacity",
                ));
            }
            let mut remaining = bytes;
            while !remaining.is_empty() {
                let n = retry(cancel, || target.write(remaining))?;
                if n == 0 {
                    return Err(ErrorKind::WriteZero.into());
                }
                if n > remaining.len() {
                    return Err(Error::new(ErrorKind::InvalidData, "invalid write count"));
                }
                if !n.is_multiple_of(alignment) {
                    return Err(Error::other("unaligned short write"));
                }
                remaining = &remaining[n..];
            }
            Ok(())
        },
    )?;
    if plan
        .expected_hash
        .is_some_and(|expected| digest != expected)
    {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "source changed since preflight",
        ));
    }
    retry(cancel, || target.flush())?;
    retry(cancel, || sync(target))?;
    rewind(target, cancel)?;
    let (verified, actual) = pump(
        target,
        Options {
            expected_bytes: Some(len),
            ..options
        },
        Phase::Verifying,
        cancel,
        &mut progress,
        |_, _| Ok(()),
    )?;
    if verified != padded_size(len, alignment)? || actual != digest {
        return Err(Error::new(ErrorKind::InvalidData, "verification failed"));
    }
    check_cancel(cancel)?;
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn fill_rejects_read_count_larger_than_remaining_slice() {
        struct Reader {
            calls: usize,
        }

        impl Read for Reader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.calls += 1;
                match self.calls {
                    1 => {
                        assert_eq!(buf.len(), 1024);
                        buf[..512].fill(1);
                        Ok(512)
                    }
                    2 => {
                        assert_eq!(buf.len(), 512);
                        Ok(1024)
                    }
                    _ => panic!("unexpected read"),
                }
            }
        }

        let mut reader = Reader { calls: 0 };
        let result = fill(
            &mut reader,
            &mut [0; 1024],
            512,
            &AtomicBool::new(false),
            &AtomicBool::new(false),
        );
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
        assert_eq!(reader.calls, 2);
    }

    #[test]
    fn preflight_digest_includes_padding_and_rejects_same_size_mutations() {
        let mut image = [0; 512];
        image[..3].copy_from_slice(b"abc");
        for (source, expected_hash, valid) in [
            (b"abc", blake3::hash(&image), true),
            (b"abd", blake3::hash(&image), false),
            (b"abc", blake3::hash(b"abc"), false),
        ] {
            let mut target = Cursor::new([0xa5; 1024]);
            let mut phases = Vec::new();
            let result = write_and_verify(
                source.as_slice(),
                &mut target,
                Plan {
                    options: Options {
                        expected_bytes: Some(3),
                        alignment: 512,
                        queue_depth: 1,
                    },
                    capacity: 1024,
                    expected_hash: Some(expected_hash),
                },
                |_| Ok(()),
                &AtomicBool::new(false),
                |event| phases.push(event.phase),
            );
            if valid {
                assert_eq!(result.unwrap(), 3);
                assert_eq!(phases, [Phase::Writing, Phase::Verifying]);
                assert_eq!(target.get_ref()[..512], image);
            } else {
                assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
                assert_eq!(phases, [Phase::Writing]);
            }
            assert_eq!(target.get_ref()[512..], [0xa5; 512]);
        }
    }
}
