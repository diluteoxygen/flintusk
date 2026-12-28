use super::device_line;
use flintusk_writer::Progress;
use flintusk_writer::flash::Prepared;
use std::ffi::OsStr;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

static CANCEL: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
fn listen() -> io::Result<()> {
    extern "C" fn interrupt(_: libc::c_int) {
        CANCEL.store(true, Ordering::Release);
    }
    // SAFETY: the handler is static and only uses an atomic store. This
    // single-command process exits after the transfer and worker cleanup.
    if unsafe { libc::signal(libc::SIGINT, interrupt as *const () as libc::sighandler_t) }
        == libc::SIG_ERR
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn listen() -> io::Result<()> {
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler,
    };
    unsafe extern "system" fn interrupt(event: u32) -> i32 {
        if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
            CANCEL.store(true, Ordering::Release);
            return 1;
        }
        0
    }
    // SAFETY: static handler and token outlive all console control threads.
    if unsafe { SetConsoleCtrlHandler(Some(interrupt), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn reject(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn answer(input: &mut impl BufRead, out: &mut impl Write, prompt: &str) -> io::Result<String> {
    write!(out, "{prompt}: ")?;
    out.flush()?;
    let mut line = String::new();
    input.take(4096).read_line(&mut line)?;
    if line.pop() != Some('\n') {
        return Err(reject("missing or truncated confirmation"));
    }
    if line.ends_with('\r') {
        line.pop();
    }
    if line.is_empty() || line.len() > 4094 || line.contains(char::is_control) {
        return Err(reject("confirmation cancelled or invalid"));
    }
    Ok(line)
}

fn write_warning(out: &mut impl Write, source: u64, target: u64) -> io::Result<()> {
    write!(
        out,
        "The entire target will be erased. Source: {source} bytes. Target: {target} bytes."
    )?;
    if target > source {
        let remaining = target - source;
        write!(out, " The remaining {remaining} bytes will be zero-filled.")?;
    }
    writeln!(out)
}

fn write_progress(out: &mut impl Write, p: Progress) -> io::Result<()> {
    write!(out, "\r{:?}: {}", p.phase, p.bytes)?;
    if let Some(total) = p.total {
        write!(out, "/{total}")?;
    }
    write!(out, " bytes")?;
    if let Some(eta) = p.eta {
        write!(out, " ETA {}s", eta.as_secs())?;
    }
    out.flush()
}

fn require_terminals(stdin: bool, stderr: bool) -> io::Result<()> {
    if !stdin || !stderr {
        return Err(reject("flash requires a terminal on stdin and stderr"));
    }
    Ok(())
}

pub fn run(path: &Path, id: &OsStr) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut out = io::stderr().lock();
    require_terminals(input.is_terminal(), out.is_terminal())?;
    let id = id.to_str().ok_or_else(|| reject("invalid device ID"))?;
    let prepared = Prepared::new(path, id, &CANCEL)?;
    let bytes = prepared.bytes();
    let physical = prepared.device().size_bytes;
    writeln!(out, "Source: {path:?}")?;
    writeln!(out, "Target: {}", device_line(prepared.device()))?;
    write_warning(&mut out, bytes, physical)?;
    writeln!(
        out,
        "Blank line cancels. Ctrl+C during transfer may leave an incomplete target."
    )?;
    let size = answer(&mut input, &mut out, "Type the exact target size in bytes")?;
    let label = answer(
        &mut input,
        &mut out,
        "Type the exact target label without quotes",
    )?;
    listen()?;
    let written = prepared.execute(&size, &label, &CANCEL, |p| write_progress(&mut out, p))?;
    writeln!(
        out,
        "\nVerified {written} bytes ({physical} including padding)."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use flintusk_writer::Phase;
    use std::time::Duration;

    #[test]
    fn flash_requires_both_terminals() {
        for (stdin, stderr) in [(false, false), (false, true), (true, false)] {
            let error = require_terminals(stdin, stderr).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(
                error.to_string(),
                "flash requires a terminal on stdin and stderr"
            );
        }
        require_terminals(true, true).unwrap();
    }

    #[test]
    fn writing_reports_full_transfer_with_eta() {
        let mut out = Vec::new();
        let progress = Progress {
            phase: Phase::Writing,
            bytes: 40_960,
            total: Some(4_198_400),
            eta: Some(Duration::from_secs(12)),
        };
        write_progress(&mut out, progress).unwrap();
        assert_eq!(out, b"\rWriting: 40960/4198400 bytes ETA 12s");
    }

    #[test]
    fn verification_reports_completion_including_padding() {
        let mut out = Vec::new();
        let progress = Progress {
            phase: Phase::Verifying,
            bytes: 4_198_400,
            total: Some(4_198_400),
            eta: None,
        };
        write_progress(&mut out, progress).unwrap();
        assert_eq!(out, b"\rVerifying: 4198400/4198400 bytes");
    }

    #[test]
    fn exact_size_transfer_reports_both_phases() {
        for phase in [Phase::Writing, Phase::Verifying] {
            let mut out = Vec::new();
            let progress = Progress {
                phase,
                bytes: 20_480,
                total: Some(40_960),
                eta: None,
            };
            write_progress(&mut out, progress).unwrap();
            assert_eq!(out, format!("\r{phase:?}: 20480/40960 bytes").as_bytes());
        }
    }

    #[test]
    fn unknown_total_shows_only_processed_bytes_and_available_eta() {
        let mut out = Vec::new();
        let progress = Progress {
            phase: Phase::Verifying,
            bytes: 8192,
            total: None,
            eta: Some(Duration::from_secs(3)),
        };
        write_progress(&mut out, progress).unwrap();
        assert_eq!(out, b"\rVerifying: 8192 bytes ETA 3s");
    }

    #[test]
    fn warns_of_full_erasure_and_counts_zero_filled_bytes() {
        for (source, target, expected) in [
            (
                4096,
                4096,
                "The entire target will be erased. Source: 4096 bytes. Target: 4096 bytes.\n",
            ),
            (
                3584,
                4096,
                "The entire target will be erased. Source: 3584 bytes. Target: 4096 bytes. The remaining 512 bytes will be zero-filled.\n",
            ),
            (
                40_960,
                4_198_400,
                "The entire target will be erased. Source: 40960 bytes. Target: 4198400 bytes. The remaining 4157440 bytes will be zero-filled.\n",
            ),
        ] {
            let mut out = Vec::new();
            write_warning(&mut out, source, target).unwrap();
            assert_eq!(out, expected.as_bytes());
        }
    }

    #[test]
    fn refuses_unterminated_oversized_or_control_answers() {
        for line in ["", "\n", "USB", "USB\r\nextra\0\n", "USB\x1b\n"] {
            let mut input = line.as_bytes();
            if line.starts_with("USB\r\n") {
                assert_eq!(answer(&mut input, &mut Vec::new(), "").unwrap(), "USB");
            }
            assert!(answer(&mut input, &mut Vec::new(), "").is_err());
        }
        for length in [4095, 4096] {
            let line = format!("{}\n", "x".repeat(length));
            assert!(answer(&mut line.as_bytes(), &mut Vec::new(), "").is_err());
        }
    }
}
