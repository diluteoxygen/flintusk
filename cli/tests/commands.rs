use std::{
    ffi::OsStr,
    fs,
    path::PathBuf,
    process::{self, Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

#[path = "../../image/tests/support/iso.rs"]
mod disc;
#[path = "../../image/tests/support/wim.rs"]
mod fixture;

const GUID: &str = "00112233445566778899aabbccddeeff";

fn run(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Output {
    Command::new(env!("CARGO_BIN_EXE_flintusk"))
        .args(args)
        .output()
        .unwrap()
}

struct Fixtures(PathBuf);

impl Fixtures {
    fn new() -> Self {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "flintusk-commands-{}-{}",
            process::id(),
            stamp.as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("image.raw"));
        let _ = fs::remove_file(self.0.join("empty.raw"));
        let _ = fs::remove_dir(&self.0);
    }
}

#[test]
fn version() {
    let output = run(["--version"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        output.stdout,
        format!("flintusk {}\n", env!("CARGO_PKG_VERSION")).as_bytes()
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn size() {
    let fixtures = Fixtures::new();
    let image = fixtures.0.join("image.raw");
    fs::write(&image, b"flintusk").unwrap();
    let output = run([OsStr::new("size"), image.as_os_str()]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"8\n");
    assert!(output.stderr.is_empty());

    let empty = fixtures.0.join("empty.raw");
    fs::write(&empty, b"").unwrap();
    let missing = fixtures.0.join("missing.raw");
    let missing_error = missing.metadata().unwrap_err();
    assert_eq!(missing_error.kind(), std::io::ErrorKind::NotFound);
    let missing_message = missing_error.to_string();
    for (path, message) in [(&empty, "image is empty"), (&missing, &missing_message)] {
        let output = run([OsStr::new("size"), path.as_os_str()]);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(
            output.stderr,
            format!("{}: {message}\n", path.display()).as_bytes()
        );
    }

    let directory = fixtures.0.clone();
    drop(fixtures);
    assert!(!directory.try_exists().unwrap());
}

#[cfg(unix)]
#[test]
fn size_escapes_control_characters_in_error_paths() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty\n\x1b[31m.raw");
    fs::write(&empty, b"").unwrap();

    let output = run([OsStr::new("size"), empty.as_os_str()]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let expected = dir.path().join(r"empty\n\u{1b}[31m.raw");
    assert_eq!(
        output.stderr,
        format!("{}: image is empty\n", expected.display()).as_bytes()
    );
}

#[test]
fn mode_reports_source_path_and_reason_without_writing_files() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.iso");
    let missing_error = missing.metadata().unwrap_err();
    assert_eq!(missing_error.kind(), std::io::ErrorKind::NotFound);
    let missing_message = missing_error.to_string();
    let mut malformed = vec![0; 16 * 2048];
    malformed.extend_from_slice(b"\x01CD001");

    for (name, expected, source, reason) in [
        ("missing.iso", "missing.iso", None, missing_message.as_str()),
        (
            "empty.iso",
            "empty.iso",
            Some(&b""[..]),
            "expected an ISO9660 image",
        ),
        (
            "bad.iso",
            "bad.iso",
            Some(malformed.as_slice()),
            "truncated ISO volume descriptor",
        ),
        #[cfg(unix)]
        (
            "bad\n\x1b[31m.iso",
            r"bad\n\u{1b}[31m.iso",
            Some(malformed.as_slice()),
            "truncated ISO volume descriptor",
        ),
    ] {
        let path = dir.path().join(name);
        if let Some(bytes) = source {
            fs::write(&path, bytes).unwrap();
        }

        let output = run([OsStr::new("mode"), path.as_os_str()]);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(
            output.stderr,
            format!("{}: {reason}\n", dir.path().join(expected).display()).as_bytes()
        );
        if let Some(bytes) = source {
            assert_eq!(fs::read(&path).unwrap(), bytes);
            fs::remove_file(&path).unwrap();
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn flash_rejects_nonterminal_before_source_or_device_access() {
    let output = run(["flash", "missing.img", "fixture"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires a terminal"));
}

#[test]
fn invalid_arguments() {
    let list = if cfg!(any(target_os = "linux", windows)) {
        "list | "
    } else {
        ""
    };
    let help = run(["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(help.stderr.is_empty());
    let usage = String::from_utf8(help.stdout).unwrap();
    assert!(usage.starts_with(&format!(
        "Usage: flintusk {list}size <raw-image> | --version"
    )));
    assert!(usage.contains("--progress") && usage.contains("--cancel-file"));
    for command in ["plan", "image", "split", "inspect", "hybrid"] {
        assert!(usage.contains(&format!("flintusk {command} ")));
    }

    for args in [
        &[][..],
        &[""][..],
        &["size"][..],
        &["unknown"][..],
        &["size", "image.raw", "extra"][..],
        &["--version", "extra"][..],
        &["plan", "x", "bad"][..],
        &["plan", "x", GUID, "--unknown"][..],
        &["--cancel-file"][..],
        &["--progress", "--progress", "plan", "x", GUID][..],
        &["plan", "x", GUID, "--tree", "--boot"][..],
        &["plan", "x", GUID, "--long-names", "--long-names"][..],
        &["plan", "x", GUID, "--split", "4294967296"][..],
        &["plan", "x", GUID, "--mbr"][..],
        &["image", "x", "y", "512", GUID, "--gpt", GUID][..],
        &["image", "x", "y", "512", GUID, "--mbr", "--mbr"][..],
        &["image", "x", "y", "512", GUID, "--capacity", "512"][..],
        &["hybrid", "x", "y", "--tree"][..],
        &["image", "x", "y", "18446744073709551616", GUID][..],
        &["image", "x", "y", "-1", GUID][..],
        &["split", "x", "y", "0", GUID][..],
        &["split", "x", "y", "300", "00000000000000000000000000000000"][..],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_eq!(output.stderr, usage.as_bytes(), "{args:?}");
    }
}

mod media {
    use super::*;

    const SIZE: &str = "35651584";

    fn invoke(dir: &std::path::Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_flintusk"))
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap()
    }

    fn success(output: Output) -> String {
        assert_eq!(output.status.code(), Some(0), "{:?}", output.stderr);
        assert!(output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    }

    fn failure(output: Output) {
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }

    #[test]
    fn plan_new_image_and_split_use_the_same_lengths_and_guid() {
        use std::io::{Read, Seek, SeekFrom};
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let wim = fixture::wim(&[(0, 20), (2, 10)]);
        fs::write(dir.join("input.iso"), disc::iso(&wim, false)).unwrap();
        fs::write(dir.join("source.wim"), &wim).unwrap();
        let run = |args: &[&str]| invoke(dir, args);
        let plan = success(run(&["plan", "input.iso", GUID, "--split", "286"]));
        assert!(plan.contains("SOURCES/INSTALL.SWM\t276\n"));
        assert!(plan.contains("SOURCES/INSTALL2.SWM\t286\n"));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
        let summary = success(run(&[
            "image",
            "input.iso",
            "out.img",
            SIZE,
            GUID,
            "--split",
            "286",
        ]));
        assert_eq!(summary, plan);
        let mut out = fs::File::open(dir.join("out.img")).unwrap();
        assert_eq!(out.metadata().unwrap().len(), 35_651_584);
        let mut boot = [0; 512];
        out.read_exact(&mut boot).unwrap();
        assert_eq!(&boot[82..90], b"FAT32   ");
        let sectors = u32::from_le_bytes(boot[36..40].try_into().unwrap());
        out.seek(SeekFrom::Start((32 + 2 * u64::from(sectors) + 2) * 512))
            .unwrap();
        let mut first = vec![0; 276];
        out.read_exact(&mut first).unwrap();
        assert_eq!(&first[..8], b"MSWIM\0\0\0");
        assert_eq!(&first[24..28], &[0, 0x11, 0x22, 0x33]);
        let parts = success(run(&["split", "source.wim", "parts", "286", GUID]));
        assert_eq!(parts, "install.swm\t276\ninstall2.swm\t286\n");
        assert_eq!(
            fs::read(dir.join("parts").join("install.swm")).unwrap(),
            first
        );
        let with_boot = success(run(&[
            "image",
            "input.iso",
            "boot.img",
            SIZE,
            GUID,
            "--boot",
        ]));
        assert!(with_boot.contains("SOURCES/INSTALL.WIM\t346\n"));
        assert!(with_boot.contains("SOURCES/BOOT.WIM\t4\n"));
        assert!(with_boot.contains("EFI/BOOT/BOOTX64.EFI\t3\n"));
    }

    #[test]
    fn invalid_or_existing_outputs_and_failed_builds_leave_no_partial_image() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let original = disc::iso(&fixture::wim(&[(2, 10), (0, 20)]), false);
        fs::write(dir.join("iso"), &original).unwrap();
        fs::write(dir.join("existing"), b"untouched").unwrap();
        fs::hard_link(dir.join("iso"), dir.join("alias")).unwrap();
        for args in [
            &["plan", "existing", GUID][..],
            &["plan", ".", GUID][..],
            &["image", "iso", "iso", SIZE, GUID][..],
            &["image", "iso", "alias", SIZE, GUID][..],
            &["image", "iso", "existing", SIZE, GUID][..],
            &["image", "iso", "new", "512", GUID][..],
            &["image", "iso", "new", SIZE, GUID, "--split", "285"][..],
            &["image", "existing", "new", SIZE, GUID][..],
            &["split", "iso", "new", "300", GUID][..],
        ] {
            failure(invoke(dir, args));
            assert_eq!(fs::read_dir(dir).unwrap().count(), 3);
        }
        assert_eq!(fs::read(dir.join("iso")).unwrap(), original);
        assert_eq!(fs::read(dir.join("existing")).unwrap(), b"untouched");
    }

    #[test]
    fn explicit_partition_plan_agrees_with_the_read_only_inspector() {
        use std::io::{Seek, SeekFrom, Write};
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let id = "102132435465768798a9bacbdcedfe0f";
        let partition = "ffeeddccbbaa99887766554433221100";
        fs::write(dir.join("iso"), disc::iso(&fixture::wim(&[(2, 10)]), false)).unwrap();
        for (name, flags, geometry) in [
            ("mbr", &["--mbr"][..], "mbr\t35651584\t1048576\t34603008\n"),
            (
                "gpt",
                &["--gpt", id, partition][..],
                "gpt\t35651584\t1048576\t34586112\n",
            ),
        ] {
            let mut args = vec!["plan", "iso", GUID, "--capacity", SIZE];
            args.extend_from_slice(flags);
            let expected = success(invoke(dir, &args));
            assert!(expected.contains("copy\t276\tfits-fat32\n"));
            assert!(expected.contains(geometry));
            assert!(!dir.join(name).exists());
            let mut args = vec!["image", "iso", name, SIZE, GUID];
            args.extend_from_slice(flags);
            assert_eq!(success(invoke(dir, &args)), expected);
            assert_eq!(success(invoke(dir, &["inspect", name])), geometry);
        }
        let mut gpt = fs::OpenOptions::new()
            .write(true)
            .open(dir.join("gpt"))
            .unwrap();
        gpt.seek(SeekFrom::End(-512)).unwrap();
        gpt.write_all(b"!").unwrap();
        drop(gpt);
        failure(invoke(dir, &["inspect", "gpt"]));
        failure(invoke(
            dir,
            &["image", "iso", "out", SIZE, GUID, "--gpt", id, id],
        ));
        assert!(!dir.join("out").exists());
    }

    #[test]
    fn only_detected_hybrids_can_be_copied_as_raw_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut bytes = disc::iso(&fixture::wim(&[(2, 10)]), false);
        fs::write(dir.join("iso"), &bytes).unwrap();
        failure(invoke(dir, &["hybrid", "iso", "out"]));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        bytes[450] = 0x17;
        bytes[458] = 192;
        bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
        fs::write(dir.join("iso"), &bytes).unwrap();
        let output = success(invoke(dir, &["hybrid", "iso", "out"]));
        assert_eq!(output, "hybrid\t98304\tisohybrid-verified\n");
        assert_eq!(fs::read(dir.join("out")).unwrap(), bytes);
        failure(invoke(dir, &["hybrid", "iso", "out"]));
        failure(invoke(dir, &["hybrid", "iso", "iso"]));
    }

    #[test]
    fn progress_is_opt_in_and_cancellation_has_no_success_output() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(dir.join("iso"), disc::iso(&fixture::wim(&[(2, 10)]), false)).unwrap();
        let expected = success(invoke(dir, &["plan", "iso", GUID]));
        fs::write(dir.join("stop"), b"").unwrap();
        let args = [
            "--progress",
            "--cancel-file",
            "stop",
            "image",
            "iso",
            "out",
            SIZE,
            GUID,
        ];
        let result = invoke(dir, &args);
        assert_eq!(result.status.code(), Some(0));
        assert_eq!(result.stdout, expected.as_bytes());
        let log = String::from_utf8(result.stderr).unwrap();
        assert!(log.starts_with("Planning: 0/?"));
        assert!(log.contains("Writing: 276/276"));
        assert!(log.contains("Finalizing: 276/276"));
        assert!(
            log.lines()
                .last()
                .unwrap()
                .starts_with("Published: 276/276")
        );
        fs::write(dir.join("stop"), b"cancel").unwrap();
        let result = invoke(
            dir,
            &["--cancel-file", "stop", "image", "iso", "next", SIZE, GUID],
        );
        assert!(String::from_utf8_lossy(&result.stderr).contains("cancelled"));
        failure(result);
        failure(invoke(
            dir,
            &[
                "--cancel-file",
                "missing",
                "image",
                "iso",
                "next",
                SIZE,
                GUID,
            ],
        ));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn mode_reports_broken_stdout_without_source_path() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("input.iso");
        fs::write(&source, disc::iso(&fixture::wim(&[(2, 10)]), false)).unwrap();

        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let result = Command::new(env!("CARGO_BIN_EXE_flintusk"))
            .arg("mode")
            .arg(&source)
            .stdout(writer)
            .output()
            .unwrap();

        assert_eq!(result.status.code(), Some(1));
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
        assert!(stderr.starts_with("flintusk: "), "{stderr:?}");
        assert!(stderr.contains("Broken pipe"), "{stderr:?}");
        assert!(!stderr.contains("input.iso"), "{stderr:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn broken_pipes_preserve_publication_status() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(dir.join("source.wim"), fixture::wim(&[(2, 10)])).unwrap();
        let mut cli = Command::new(env!("CARGO_BIN_EXE_flintusk"));
        cli.current_dir(dir)
            .args(["--progress", "split", "source.wim", "parts", "300", GUID]);

        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let result = cli.stderr(writer).output().unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);

        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let result = cli
            .stderr(process::Stdio::piped())
            .stdout(writer)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("published; stdout report failed")
        );
        failure(result);
        assert_eq!(
            fs::metadata(dir.join("parts/install.swm")).unwrap().len(),
            276
        );
        assert_eq!(fs::read_dir(dir.join("parts")).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_paths_are_not_lossily_converted() {
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join(OsStr::from_bytes(b"input-\xff.wim"));
        let output = temp.path().join(OsStr::from_bytes(b"parts-\xfe"));
        fs::write(&source, fixture::wim(&[(2, 10)])).unwrap();
        let result = run([
            OsStr::new("split"),
            source.as_os_str(),
            output.as_os_str(),
            OsStr::new("300"),
            OsStr::new(GUID),
        ]);
        assert_eq!(success(result), "install.swm\t276\n");
        assert_eq!(fs::metadata(output.join("install.swm")).unwrap().len(), 276);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_sources_or_destinations() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(dir.join("iso"), disc::iso(&fixture::wim(&[(2, 12)]), false)).unwrap();
        symlink("iso", dir.join("input-link")).unwrap();
        symlink("missing", dir.join("output-link")).unwrap();
        symlink(".", dir.join("parent-link")).unwrap();
        failure(invoke(dir, &["plan", "input-link", GUID]));
        for output in ["output-link", "parent-link/out.img"] {
            failure(invoke(dir, &["image", "iso", output, SIZE, GUID]));
        }
        assert_eq!(fs::read_dir(dir).unwrap().count(), 4);
    }
}
