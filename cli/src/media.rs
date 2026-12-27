use flintusk_image::{
    DiskFormat, DiskLayout, Fat32Names, InstallMode, MediaObserver, MediaPhase, MediaProgress,
    WindowsFiles, WindowsOptions, WindowsPlan, open_media_source,
};
use flintusk_writer::{MediaOperation, MediaOutcome};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

pub fn usage() -> String {
    let list = if cfg!(any(target_os = "linux", windows)) {
        "list | "
    } else {
        ""
    };
    format!(
        "Usage: flintusk {list}size <raw-image> | --version | --help\n\
         flintusk plan <iso> <guid> [--capacity <bytes>] [options]\n\
         flintusk image <iso> <new-image> <capacity> <guid> [options]\n\
         flintusk split <wim> <new-directory> <bytes> <guid>\n\
         flintusk hybrid <isohybrid> <new-image>\n\
         flintusk inspect <image>\n\
         Before a media command: [--progress] [--cancel-file <existing-empty-file>]\n\
         Progress goes to stderr. Append a byte to that regular file to cancel.\n\
         Options: [--split <bytes>] [--boot | --tree] [--long-names]\n\
         With capacity: [--mbr | --gpt <disk-guid> <partition-guid>] (default: FAT32 volume)\n\
         Decimal bytes; GUID = 32 hex digits in on-disk order. Default: auto, install only.\n"
    )
}

fn number(arg: &OsStr) -> Option<u64> {
    let text = arg.to_str()?;
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|&n| n > 0)
}

fn guid(arg: &OsStr) -> Option<[u8; 16]> {
    let text = arg.to_str()?;
    if text.len() != 32 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut guid = [0; 16];
    for (index, byte) in guid.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    (guid != [0; 16] && guid != [0xff; 16]).then_some(guid)
}

fn windows<'a>(
    input: &'a Path,
    output: Option<(&'a Path, u64)>,
    id: &OsStr,
    mut flags: &[OsString],
) -> Option<MediaOperation<'a>> {
    let mut options = WindowsOptions::new(guid(id)?);
    let mut format = DiskFormat::Volume;
    let mut capacity = output.map(|(_, size)| size);
    while !flags.is_empty() {
        match flags {
            [flag, size, rest @ ..] if flag == "--capacity" && capacity.is_none() => {
                capacity = Some(number(size)?);
                flags = rest;
            }
            [flag, rest @ ..] if flag == "--mbr" && format == DiskFormat::Volume => {
                format = DiskFormat::Mbr;
                flags = rest;
            }
            [flag, disk, part, rest @ ..] if flag == "--gpt" && format == DiskFormat::Volume => {
                format = DiskFormat::Gpt {
                    disk_guid: guid(disk)?,
                    partition_guid: guid(part)?,
                };
                flags = rest;
            }
            [flag, limit, rest @ ..] if flag == "--split" && options.mode == InstallMode::Auto => {
                options.mode =
                    InstallMode::Split(number(limit).filter(|&n| n <= u64::from(u32::MAX))?);
                flags = rest;
            }
            [flag, rest @ ..] if flag == "--boot" && options.files == WindowsFiles::Install => {
                options.files = WindowsFiles::WithBoot;
                flags = rest;
            }
            [flag, rest @ ..] if flag == "--tree" && options.files == WindowsFiles::Install => {
                options.files = WindowsFiles::Tree;
                flags = rest;
            }
            [flag, rest @ ..] if flag == "--long-names" && options.names == Fat32Names::Strict => {
                options.names = Fat32Names::Long;
                flags = rest;
            }
            _ => return None,
        }
    }
    match capacity {
        Some(capacity) => Some(MediaOperation::Image {
            input,
            output: output.map(|(path, _)| path),
            capacity,
            format,
            options,
        }),
        None if format == DiskFormat::Volume => Some(MediaOperation::Plan(input, options)),
        None => None,
    }
}

pub struct Command<'a> {
    operation: MediaOperation<'a>,
    progress: bool,
    cancel: Option<&'a Path>,
}

pub fn parse(mut args: &[OsString]) -> Option<Command<'_>> {
    let mut progress = false;
    let mut cancel = None;
    loop {
        match args {
            [flag, rest @ ..] if flag == "--progress" && !progress => {
                progress = true;
                args = rest;
            }
            [flag, path, rest @ ..] if flag == "--cancel-file" && cancel.is_none() => {
                cancel = Some(Path::new(path));
                args = rest;
            }
            _ => break,
        }
    }
    let operation = match args {
        [command, input, id, flags @ ..] if command == "plan" => {
            windows(Path::new(input), None, id, flags)
        }
        [command, input, output, capacity, id, flags @ ..] if command == "image" => windows(
            Path::new(input),
            Some((Path::new(output), number(capacity)?)),
            id,
            flags,
        ),
        [command, input, output, limit, id] if command == "split" => Some(MediaOperation::Split(
            Path::new(input),
            Path::new(output),
            number(limit)?,
            guid(id)?,
        )),
        [command, input] if command == "inspect" => Some(MediaOperation::Inspect(Path::new(input))),
        [command, input, output] if command == "hybrid" => {
            Some(MediaOperation::Hybrid(Path::new(input), Path::new(output)))
        }
        _ => None,
    }?;
    Some(Command {
        operation,
        progress,
        cancel,
    })
}

struct Monitor<W> {
    log: Option<W>,
    cancel: Option<File>,
    phase: Option<MediaPhase>,
    last: u64,
    started: Instant,
    failure: Option<io::Error>,
}

impl<W: Write> Monitor<W> {
    fn new(log: Option<W>, cancel: Option<File>) -> Self {
        Self {
            log,
            cancel,
            phase: None,
            last: 0,
            started: Instant::now(),
            failure: None,
        }
    }

    fn show(&mut self, event: MediaProgress) -> io::Result<()> {
        let Some(log) = &mut self.log else {
            return Ok(());
        };
        if self.phase != Some(event.phase) {
            self.phase = Some(event.phase);
            self.started = Instant::now();
        } else if event.bytes.saturating_sub(self.last) < 4 << 20
            && Some(event.bytes) != event.total
        {
            return Ok(());
        }
        self.last = event.bytes;
        let total = event
            .total
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into());
        write!(log, "{:?}: {}/{total} bytes", event.phase, event.bytes)?;
        if let Some(eta) = event.eta(self.started.elapsed())
            && eta.as_secs() != 0
        {
            write!(log, " (~{} s left in phase)", eta.as_secs())?;
        }
        writeln!(log)?;
        log.flush()
    }
}

impl<W: Write> MediaObserver for Monitor<W> {
    fn progress(&mut self, event: MediaProgress) {
        if self.failure.is_none() {
            self.failure = self.show(event).err();
        }
    }

    fn check(&self) -> io::Result<()> {
        if let Some(error) = &self.failure {
            return Err(io::Error::new(
                error.kind(),
                format!("progress output failed: {error}"),
            ));
        }
        if let Some(cancel) = &self.cancel
            && cancel.metadata()?.len() != 0
        {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        Ok(())
    }
}

fn geometry(out: &mut impl Write, layout: DiskLayout) -> io::Result<()> {
    let scheme = match layout.format {
        DiskFormat::Volume => "volume",
        DiskFormat::Mbr => "mbr",
        DiskFormat::Gpt { .. } => "gpt",
    };
    writeln!(
        out,
        "{scheme}\t{}\t{}\t{}",
        layout.size_bytes, layout.partition_offset, layout.partition_bytes,
    )
}

fn report(
    out: &mut impl Write,
    plan: &WindowsPlan,
    request: InstallMode,
    layout: Option<DiskLayout>,
) -> io::Result<()> {
    let mode = if plan.split { "split" } else { "copy" };
    let reason = match request {
        InstallMode::Split(_) => "explicit-limit",
        InstallMode::Auto if plan.split => "exceeds-fat32",
        InstallMode::Auto => "fits-fat32",
    };
    writeln!(out, "{mode}\t{}\t{reason}", plan.total_bytes)?;
    if let Some(layout) = layout.filter(|l| l.format != DiskFormat::Volume) {
        geometry(out, layout)?;
    }
    for entry in &plan.entries {
        if !entry.is_dir {
            writeln!(out, "{}\t{}", entry.path, entry.size_bytes)?;
        }
    }
    Ok(())
}

impl Command<'_> {
    pub fn run(self) -> io::Result<()> {
        let cancel = self.cancel.map(open_media_source).transpose()?;
        let mut monitor = Monitor::new(self.progress.then(|| io::stderr().lock()), cancel);
        let result = self.operation.run(&mut monitor)?;
        if let Some(error) = monitor.failure {
            return Err(io::Error::new(
                error.kind(),
                format!("published; progress failed: {error}"),
            ));
        }
        let published = matches!(
            self.operation,
            MediaOperation::Image {
                output: Some(_),
                ..
            } | MediaOperation::Hybrid(..)
                | MediaOperation::Split(..)
        );
        let report = write_report(result);
        if published {
            return report.map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("published; stdout report failed: {error}"),
                )
            });
        }
        report
    }
}

fn write_report(result: MediaOutcome) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match result {
        MediaOutcome::Windows {
            plan,
            request,
            layout,
        } => report(&mut out, &plan, request, layout)?,
        MediaOutcome::Inspected(layout) => geometry(&mut out, layout)?,
        MediaOutcome::Hybrid(bytes) => writeln!(out, "hybrid\t{bytes}\tisohybrid-verified")?,
        MediaOutcome::Split(manifest) => {
            for file in manifest.parts {
                writeln!(out, "{}\t{}", file.name, file.size_bytes)?;
            }
        }
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reporting_flush_failure_stops_work() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("flush failed"))
            }
        }
        let mut monitor = Monitor::new(Some(Broken), None);
        monitor.progress(MediaProgress {
            phase: MediaPhase::Planning,
            bytes: 0,
            total: None,
        });
        assert!(
            monitor
                .check()
                .unwrap_err()
                .to_string()
                .contains("flush failed")
        );
    }

    #[test]
    fn checks_the_open_cancel_file_until_publication() {
        let mut flag = tempfile::tempfile().unwrap();
        let monitor = Monitor::new(None::<io::Sink>, Some(flag.try_clone().unwrap()));
        monitor.check().unwrap();
        flag.write_all(b"stop").unwrap();
        assert_eq!(
            monitor.check().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }
}
