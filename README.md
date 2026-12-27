# Flintusk

Bootable USB writer in development. On Linux, `list` shows drives and
refusal reasons using UDisks2 and sysfs. The `size` command reports the size of
a nonempty raw image in bytes.

    cargo run -- list
    cargo run -- size disk.img

Run `make check` with rustfmt, Clippy and the `x86_64-pc-windows-gnu`
Rust target installed. Windows is checked without linking.

## Linux USB writing (alpha)

`flintusk flash <raw-image> <device-id>` destroys data on the selected USB
drive. Hardware validation is pending. Use `flintusk list` to find the ID.
Check the displayed target, then type its exact decimal byte count and
label at the terminal. A blank line cancels before authorization. UDisks2
may request authentication. No automatic unmount is attempted.

Use a stable regular file without links. Supply an uncompressed `.img`
or `.raw` with a 55 AA boot signature, or a detected hybrid `.iso`, in
whole 512-byte sectors. A signature alone cannot establish bootability.
The command writes from offset zero, syncs and verifies the written range
by reading it back. Bytes beyond that range remain unchanged. Interrupting
the write can leave an unusable drive.

## Windows media

These commands work only on regular files, not devices. Use a stable,
trusted directory without symlinks or reparse points. Source and destination
must be distinct. Images and directories must not exist. Values are decimal
bytes. Set IDs are exactly 32 hex digits, in file byte order, with no
separators; use a new value for each output set. Example syntax:

```sh
flintusk plan input.iso 00112233445566778899aabbccddeeff
flintusk image input.iso fresh.img 8589934592 00112233445566778899aabbccddeeff --boot
flintusk image input.iso split.img 8589934592 112233445566778899aabbccddeeff00 --split 3800000000
flintusk split input.wim parts 3800000000 2233445566778899aabbccddeeff0011
```

`plan` is read-only. Image capacity must be divisible by 512 and large
enough for FAT32, the data and each file's cluster padding. Add `--capacity`
to the plan to check fresh-volume geometry, slots and cluster rounding.
The default image is a FAT32 volume at offset zero. `plan` and `image` write
mode, total logical bytes and reason (`fits-fat32`, `exceeds-fat32` or
`explicit-limit`), optional partition geometry, then file names and lengths.
Fields are tab-separated. `split` lists part names and lengths. Exit 0 means success, 1
an operational failure and 2 invalid syntax. Run `flintusk --help` offline.

Prefix a media command with `--progress` for phase/byte updates and
per-phase ETA on stderr. Stdout remains machine-readable. For cooperative
cancellation supply an existing, separate empty regular file:

```sh
flintusk --progress --cancel-file stop.flag image input.iso output.img 1073741824 \
  00112233445566778899aabbccddeeff --tree --long-names
```

Append a byte to **that same file** to cancel; replacing or deleting its
name is not a signal. The process only reads the flag. Checks occur at
operation boundaries, between transfers and through finalization. A
blocking call, preflight or formatting pass may finish first. Cancellation
after host publication cannot undo it. A reporting error after publication
also leaves the complete output in place. After `Published`, typed operations
treat `Interrupted` from the observer as late cancellation; other observer
errors are returned with a publication notice. Check the output before retry.

`flintusk_writer::MediaOperation::run` is the shared typed regular-file
interface. Pass a `MediaObserver` or `&mut ()`. Planning has an unknown
total. Writing counts logical output bytes; hybrid verification starts its
own counter. `Published` follows successful host publication, not just
the last data byte or the inner FAT commit. Read-only requests instead
return a `MediaOutcome` without a publication event. Temporary images are
created beside the destination and published without replacement. Trust
and control every parent throughout; checks cannot lock out concurrent
directory substitution. On Windows use local drive-absolute or ordinary
relative paths, without device names, streams, namespaces or reparse points.

```sh
flintusk plan input.iso 00112233445566778899aabbccddeeff --capacity 1073741824 --mbr
flintusk image input.iso mbr.img 1073741824 00112233445566778899aabbccddeeff --mbr
flintusk image input.iso efi.img 1073741824 00112233445566778899aabbccddeeff \
  --gpt 112233445566778899aabbccddeeff00 2233445566778899aabbccddeeff0011
flintusk inspect efi.img
flintusk hybrid hybrid.iso copy.img
```

`plan_media_image` and `create_windows_image` take a `DiskFormat`. The
capacity is the **whole** file length. MBR uses one FAT32 LBA partition;
GPT takes distinct on-disk disk and partition GUIDs, writes one EFI System
Partition and reserves the final 33 sectors for the backup array/header.
Both start the volume at 1 MiB. The writer requires a new empty regular
staging file; discard it on error. `inspect` (`inspect_media_image`) reports
format, length, partition offset and partition length in bytes for canonical
Flintusk images only. It checks partition metadata including the backup,
boot sectors, FSInfo and both FAT allocation maps. It scans the allocated
prefix and free suffix in bounded buffers, allowing forward directory links.
It does not walk directories, prove ownership of links, verify payloads or
establish bootability.

`hybrid` is a separate, explicit byte copy. `copy_hybrid_image` accepts
only a detected isohybrid, uses the writer pipeline with a fresh regular
file and verifies the entire synchronized copy by BLAKE3 read-back. It
does not reformat or interpret files and reports `isohybrid-verified`.
Unknown inputs are errors, never an implicit Windows or raw-copy mode.

`flintusk_image::plan_wim_output` checks the same hard byte limit as
`write_wim_split`. Both take a seekable standalone WIM 1.13 and a nonzero,
non-all-ones set ID in on-disk byte order. For example, given a stable stream
`input`, fresh path `output` and unique `[u8; 16]` value `id`:

```rust
let mut sink = flintusk_image::WimDirectory::new(output);
let files = flintusk_image::write_wim_split(&mut input, 3_800_000_000, id, &mut sink, &mut ())?;
```

Use an exclusively controlled parent on a filesystem supporting hard links.
The writer checks compressed chunk boundaries (including XML) before
staging, using 4- or 8-byte offsets relative to the end of each table.
Absent header resources must have zero descriptors. It preserves ordinary
uncompressed, XPRESS and LZX resource bytes, does not decompress or verify
hashes and drops structurally checked integrity tables. It writes
`install.swm` even for one part. Multipart headers have no
boot fields; image metadata stays in part one. A resource is never sliced.
Only a published result indicates success. Publication across files is not
atomic; check cleanup errors and discard interrupted directories.

`plan_windows_media` inventories the install output of a seekable primary
ISO9660 volume. `install_windows_media` accepts the same `WindowsOptions` plus
an exclusively controlled, distinct regular file with a `format_fat32`
partition at the given byte offset and capacity. The ISO must remain stable.
`InstallMode::Auto` copies a structurally supported `INSTALL.WIM` unchanged
through 4,294,967,295 bytes; larger files use a 3,800,000,000-byte part cap.
`Split(n)` forces SWM at a hard cap of `n` bytes. `WithBoot` also includes
`SOURCES/BOOT.WIM` and `EFI/BOOT/BOOTX64.EFI`. These files alone do not
make a bootable Windows installation.

Strict output requires single-cluster directories and unambiguous ASCII
8.3 names (at most nine SWMs). Preflight checks both FATs, FSInfo, live
chains, free space and slots. Existing installer names in `SOURCES`,
including `INSTALL.ESD`, and ambiguous numeric WIM/ESD aliases block
installation. Errors before publication can leave unlinked
data in free clusters. A metadata I/O failure attempts restoration; inspect
`Fat32CommitError` in the I/O error. Retry only after recovery; discard an
uncertain destination. This is not a power-loss journal.

Use `--tree` instead of `--boot` to preserve the supported primary ISO9660
tree (`WindowsFiles::Tree`). The installer is selected by the exact uppercase
ISO path. All other accepted files, directories and empty files are copied;
`--split` still forces replacement of only the selected WIM. This is not a
general ISO converter. `read_iso_tree` rejects other namespaces, system-use
extensions/links, overlaps, collisions, non-ASCII names, unsafe components,
versions other than `;1` and fragmented non-installer files. Limits include
64 descriptors, 12 directory levels, 4,096 directories, 100,000 records,
64 MiB of directories, 1,024 bytes per path and 16 MiB of path text. No
ISO name is ever resolved against a host directory. If present, self and
parent records must be a leading pair with exact extents; the root is its
own parent. This additional check applies only to tree inventory.

`--long-names` opts into `Fat32Names::Long`, preserving case via checked
VFAT UTF-16 records and allocating forward directory extensions. This also
permits `INSTALL10.SWM` and later parts. Limits are 255 UTF-16 units per
component, 65,536 slots per directory and a 64 MiB directory budget across
all reachable directories, including untouched siblings and growth. Short
aliases are generated deterministically in plan order. Reopen a grown
volume only in extended mode; the older single-cluster APIs do not support
that layout. Neither mode accepts arbitrary foreign allocation patterns.

## Verification and presentation

Run `cargo test --workspace --locked --offline` with the pinned dependencies
already cached. High-offset WIM, ISO and FAT32 source fixtures use seekable
virtual files with zero-filled gaps instead of creating multi-GiB files.
The synthetic WIM, ISO and FAT32 cases exercise layouts and
failure handling, not Windows compatibility. See the
[manual checklist](docs/media-checklist.md) and the
[Linux file manifest](docs/linux-package.md).

`flintusk_writer::workflow::WriteFlow` is an in-memory UI model for a known-size
raw transfer with mandatory read-back. Select a source and a target snapshot,
display any refusal, and confirm the exact identity, label and capacity.
`begin` consumes confirmation and requests a fresh snapshot. Route progress
and errors with the returned attempt ID. Deliver events synchronously in
order with respect to cancellation. A matching `Published` after verified
`Finalizing` completes the attempt even if cancellation was just requested.
Otherwise cancellation requires an acknowledgment after cleanup; retry
keeps the source but requires a new selection and
confirmation. This model grants no access to hardware. It is not a GUI,
a device backend or a substitute for independent target authorization.

Licensed under MIT OR Apache-2.0.
