use std::io::{self, Read, Seek, SeekFrom};

pub struct VirtualFile {
    segments: Vec<(u64, Vec<u8>)>,
    length: u64,
    position: u64,
}

impl VirtualFile {
    pub fn new(prefix: Vec<u8>, length: u64) -> Self {
        Self {
            segments: Vec::new(),
            length,
            position: 0,
        }
        .with_segment(0, prefix)
    }

    pub fn with_segment(mut self, offset: u64, bytes: Vec<u8>) -> Self {
        assert!(offset <= self.length && bytes.len() as u64 <= self.length - offset);
        self.segments.push((offset, bytes));
        self
    }
}

impl Read for VirtualFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.length.saturating_sub(self.position);
        let count = remaining.min(buf.len() as u64) as usize;
        let end = self.position + count as u64;
        buf[..count].fill(0);
        for (offset, bytes) in &self.segments {
            let start = self.position.max(*offset);
            let stop = end.min(*offset + bytes.len() as u64);
            if start < stop {
                let dst = (start - self.position) as usize;
                let src = (start - *offset) as usize;
                let len = (stop - start) as usize;
                buf[dst..dst + len].copy_from_slice(&bytes[src..src + len]);
            }
        }
        self.position = end;
        Ok(count)
    }
}

impl Seek for VirtualFile {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.position = match from {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.length.checked_add_signed(delta),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}
