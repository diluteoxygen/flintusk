# Flintusk

Bootable USB writer in development. On Linux, `list` shows drives and
refusal reasons using UDisks2 and sysfs. The `size` command reports the size of
a nonempty raw image in bytes. It cannot write to devices.

    cargo run -- list
    cargo run -- size disk.img

Run `make check` with rustfmt, Clippy and the `x86_64-pc-windows-gnu`
Rust target installed. Windows is checked without linking.

Licensed under MIT OR Apache-2.0.
