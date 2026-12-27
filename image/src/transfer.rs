use crate::invalid;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaPhase {
    Planning,
    Writing,
    Verifying,
    Finalizing,
    Published,
}

/// Logical output bytes, excluding FAT padding and filesystem metadata.
/// Only `Published` indicates success, even when `bytes == total`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaProgress {
    pub phase: MediaPhase,
    pub bytes: u64,
    pub total: Option<u64>,
}

impl MediaProgress {
    /// Estimate time remaining in this phase, not in the entire operation.
    pub fn eta(self, elapsed: Duration) -> Option<Duration> {
        let remaining = self.total?.checked_sub(self.bytes)?;
        if remaining == 0 {
            return Some(Duration::ZERO);
        }
        if elapsed.is_zero() || self.bytes == 0 {
            return None;
        }
        Duration::try_from_secs_f64(elapsed.as_secs_f64() * remaining as f64 / self.bytes as f64)
            .ok()
    }
}

/// Pass `&mut ()` for no callbacks. Cancellation is cooperative; do not
/// change the input or destination from a callback.
pub trait MediaObserver {
    fn progress(&mut self, _progress: MediaProgress) {}

    fn cancelled(&self) -> bool {
        false
    }

    /// A fallible observer can also surface progress or control I/O errors here.
    fn check(&self) -> io::Result<()> {
        if self.cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        Ok(())
    }
}

impl MediaObserver for () {}

pub(crate) fn planning(observer: &mut dyn MediaObserver) -> io::Result<()> {
    observer.progress(MediaProgress {
        phase: MediaPhase::Planning,
        bytes: 0,
        total: None,
    });
    observer.check()
}

pub(crate) struct Transfer<'a> {
    pub(crate) observer: &'a mut dyn MediaObserver,
    pub(crate) bytes: u64,
    total: u64,
}

impl<'a> Transfer<'a> {
    pub(crate) fn new(observer: &'a mut dyn MediaObserver, total: u64) -> io::Result<Self> {
        let mut transfer = Self {
            observer,
            bytes: 0,
            total,
        };
        transfer.report(MediaPhase::Writing);
        transfer.observer.check()?;
        Ok(transfer)
    }

    fn report(&mut self, phase: MediaPhase) {
        self.observer.progress(MediaProgress {
            phase,
            bytes: self.bytes,
            total: Some(self.total),
        });
    }

    pub(crate) fn send(&mut self, writer: &mut impl Write, mut data: &[u8]) -> io::Result<()> {
        if data.len() as u64 > self.total - self.bytes {
            return Err(invalid("transfer exceeds planned length"));
        }
        while !data.is_empty() {
            self.observer.check()?;
            match writer.write(data) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) if n <= data.len() => {
                    self.bytes += n as u64;
                    data = &data[n..];
                    self.report(MediaPhase::Writing);
                }
                Ok(_) => return Err(invalid("writer returned an impossible byte count")),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        self.observer.check()
    }

    pub(crate) fn flush(&self, writer: &mut impl Write) -> io::Result<()> {
        loop {
            self.observer.check()?;
            match writer.flush() {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }

    pub(crate) fn finalize(&mut self) -> io::Result<()> {
        if self.bytes != self.total {
            return Err(invalid("incomplete media transfer"));
        }
        self.report(MediaPhase::Finalizing);
        self.observer.check()
    }

    pub(crate) fn published(&mut self) {
        self.report(MediaPhase::Published);
    }
}

pub(crate) struct Retry<'a, R>(&'a mut R);

impl<R: Read> Read for Retry<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl<R: Seek> Seek for Retry<'_, R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        loop {
            match self.0.seek(from) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(at) if matches!(from, SeekFrom::Start(n) if n != at) => {
                    return Err(invalid("source seek returned an unexpected position"));
                }
                result => return result,
            }
        }
    }
}

pub(crate) fn with_position<R: Seek, T>(
    source: &mut R,
    work: impl FnOnce(&mut Retry<'_, R>) -> io::Result<T>,
) -> io::Result<T> {
    let mut source = Retry(source);
    let position = source.stream_position()?;
    let result = work(&mut source);
    if let Err(error) = source.seek(SeekFrom::Start(position)) {
        let context = match result {
            Ok(_) => String::new(),
            Err(previous) => format!("{previous}; "),
        };
        return Err(io::Error::new(
            error.kind(),
            format!("{context}could not restore source position: {error}"),
        ));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta_requires_a_known_total_and_a_measurable_rate() {
        let mut event = MediaProgress {
            phase: MediaPhase::Writing,
            bytes: 0,
            total: None,
        };
        let elapsed = Duration::from_secs(2);
        assert_eq!(event.eta(elapsed), None);
        event.total = Some(300);
        assert_eq!(event.eta(elapsed), None);
        event.bytes = 100;
        assert_eq!(event.eta(Duration::ZERO), None);
        assert_eq!(event.eta(elapsed), Some(Duration::from_secs(4)));
        event.bytes = 300;
        assert_eq!(event.eta(Duration::ZERO), Some(Duration::ZERO));
        event.bytes = 301;
        assert_eq!(event.eta(elapsed), None);
    }
}
