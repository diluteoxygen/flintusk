use std::{
    ffi::OsStr,
    fs,
    path::PathBuf,
    process::{self, Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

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

#[test]
fn invalid_arguments() {
    let list = if cfg!(target_os = "linux") {
        "list | "
    } else {
        ""
    };
    let usage = format!("Usage: flintusk {list}size <raw-image> | --version\n");
    for args in [
        &[][..],
        &[""][..],
        &["size"][..],
        &["unknown"][..],
        &["size", "image.raw", "extra"][..],
        &["--version", "extra"][..],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_eq!(output.stderr, usage.as_bytes(), "{args:?}");
    }
}
