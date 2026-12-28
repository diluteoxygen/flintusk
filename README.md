# Flintusk

Flintusk is a Rust command-line tool for inspecting USB drives and building
Windows installation images. It can split a large `install.wim` into smaller
`.swm` files that fit on FAT32.

**Physical USB writing is disabled.** Linux and Windows cannot yet rule out
another writer on the disk or one of its partitions for the whole transfer.
The `flash` command refuses to proceed. Running as administrator won't change
that.

## Try it

From the repository root with a Rust 2024 toolchain, run these commands
to build the CLI and check the size of a small file you already have.

```sh
cargo build --locked -p flintusk
cargo run --locked -p flintusk -- --help
cargo run --locked -p flintusk -- size README.md
```

The last command prints the file size in bytes. It doesn't validate the
contents. To inspect drives and see why a target is refused, run
`cargo run --locked -p flintusk -- list`. Linux discovery uses UDisks2 and
sysfs. The Windows backend still needs native validation.

## Build installation media

Run `flintusk mode input.iso` to check which file operation fits the image.
The command reads the ISO without opening a destination.

| Result | Next step |
| --- | --- |
| Hybrid ISO (`raw-copy`) | Use `hybrid` to copy the image to a new file and verify it. |
| Plain Windows ISO (`windows-extract`) | Use `plan` to check space, then `image` to create a FAT32 image. |

If the result includes `--split 4294967295`, pass that option to both
`plan` and `image`. The installer needs larger parts than the default allows.

If the command refuses an image, check the reported reason before proceeding.
Use `split` to write a standalone WIM to a new directory of parts. See
the [Windows media guide](docs/windows-media.md) for examples, size limits
and verification. A successful file check does not establish bootability.

## Development

Run `make check` with rustfmt, Clippy and the `x86_64-pc-windows-gnu` Rust
target installed. It runs the tests on the host and checks Windows code
without linking. Tests use regular files and simulated devices.

[Media checklist](docs/media-checklist.md) · [Benchmarks](docs/benchmarks.md) ·
[Linux package layout](docs/linux-package.md)

Licensed under MIT OR Apache-2.0.
