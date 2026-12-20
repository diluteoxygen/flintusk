# Flintusk

Bootable USB writer in development. The CLI currently reports the size of
a nonempty raw image in bytes. It cannot write to devices.

    cargo run -- size disk.img

Run `make check` with rustfmt, Clippy and the `x86_64-pc-windows-gnu`
Rust target installed. Windows is checked without linking.

Licensed under MIT OR Apache-2.0.
