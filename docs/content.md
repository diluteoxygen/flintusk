# Flintusk Windows media implementation

Deliver a working Rust implementation and its tests in one ZIP. Start with the complete WIM serializer, connect it to the ISO and FAT32 code, then expose the workflow through the CLI. Spend the available time on code, fixtures and failure handling. The acceptance case is a fragmented ISO containing a large `SOURCES/INSTALL.WIM` that becomes a complete, independently readable set of split files in a regular FAT32 image.

## Start here on Windows

Your job is to **write the implementation**, including regression tests and usable source files. A plan or audit alone is insufficient. Work through the numbered sections in order. Finish a usable library slice before adding front ends. Continue through the follow-on queue while time remains. Do not wait for feedback between stages. The receiving maintainer will review, compile, test and integrate each slice independently on Linux. You cannot push. This branch is only a brief and a pinned checkout. Never merge it into main.

### Managed workstation

1. Use only an approved workspace and permitted tools. If this checkout is already available, start reading it immediately. Otherwise use the PowerShell commands below if permitted. If Git is unavailable, an approved source archive of this exact branch also works. If neither is available, request the public source tree and identify the missing input. Never infer repository APIs from the brief alone.
2. **No ISO download, Windows installation media, USB drive, admin access, WSL, Rust installation, terminal or running binaries is required.** Do not mount images, touch devices or partitions, run disk utilities, install software, change policy, disable protections or try alternate transfer routes around restrictions. No organization data, machine details, logs, account information or proprietary binaries in the result.
3. If shell access is disabled, use the editor to read and write source. Use portable Rust paths and byte arrays or small generated streams in tests. No binary fixture files. A simulated ISO is a sequence of bytes constructed in test code. Use a virtual reader for large offsets. Do not create multi-gigabyte files, even sparse ones. Never use live device paths in tests. Test prohibited path syntax with pure functions.
4. Create a separate deliverable folder outside the checkout in an approved location. Save each completed stage there immediately. Prefer UTF-8 source, relative paths and ordinary files. If ZIP creation is allowed, use the approved archive feature on the **contents** of that folder. If blocked, leave the same folder structure in place and report the restriction. Use only approved transfer channels. If editing is unavailable, return complete changed files labeled by relative path in batches, within applicable policies.
5. Reserve the last portion of available time for reconciling shared files, checking imports and assembling the handoff. Keep a short progress section in MANIFEST.md with the last complete stage, next function, outstanding risks and missing checks. Resume there if interrupted. A smaller coherent implementation with complete source is more useful than unfinished changes across every crate.

### Product and repository context

Flintusk is a clean-room MIT OR Apache-2.0 Rust 2024 USB writer, Linux first with shared Windows support. Never copy Rufus or other implementations. The goals are safe target selection and measured write and verification performance. No speed claims without measurements. The checkout is version 0.1.0, in milestone M3. It is **not** a finished bootable-media creator. Use the checkout as the authority if a description here drifts.

| Area | Existing work and boundaries |
| --- | --- |
| M0 | Cargo workspace, local checks, licenses. Inspect Cargo.toml, Cargo.lock and Makefile. Keep existing package names, locked dependencies and public APIs compatible. |
| M1 | core/src/lib.rs holds device policy. platform/src/lib.rs exposes DeviceEnumerator, RawDevice and Formatter. Linux enumeration uses UDisks2 and sysfs. The CLI lists refusals. System disks, mounted media and fixed disks are refused by default. Future real writes require fresh checks, size and label confirmation and unprivileged UDisks2 OpenDevice descriptor passing on Linux. Never connect this assignment to real writes. |
| M2 | image/src/lib.rs opens streams. writer/src/lib.rs and pipeline.rs handle safety, aligned writes, progress and verification. Inspect writer/tests/pipeline.rs and docs/benchmarks.md. Reuse behavior and avoid unrelated rewrites. Throughput, cancellation, ETA, direct I/O tuning, streaming archives and parallel BLAKE3 verification require separate measurements and tests. |
| M3 | image/src/partition.rs builds partition data. iso.rs handles detection, directory lookup and extents. fat32.rs handles formatting and extraction. wim.rs plans and validates layouts and visits bytes. **Plans do not produce SWM files.** Close that gap first. The pinned source includes the integrity placement fixes. Later main changes may be absent. Do not pull or rebase. |
| M4 | cli/src/main.rs exposes list, size and version. Preserve those behaviors. Add the regular-file workflow first. A future Slint GUI should consume the same progress, cancellation, refusal and result types. |
| M5–M6 | Linux deb and AppImage packaging and a human hardware checklist precede Windows device work. Windows GNU compilation is already a gate. Windows as a development host does not authorize physical-drive work. Defer the device backend until M5 is merged and benchmark results exist. |

Keep the public tree conventional. Write idiomatic Rust with small focused modules, concrete errors and comments only for non-obvious invariants. No attribution trailers, workflow notes, placeholder modules, artificial commits, unrelated formatting or changes to this file. No private configuration, telemetry, personal details or credentials. Separate implementation, tests and documentation by functional stage.

## Checkout and working limits

Use this public branch for the assignment.

```powershell
git clone --single-branch --branch assignment/windows-media https://github.com/diluteoxygen/flintusk.git
cd flintusk
git rev-parse HEAD
git diff --name-only 5ce5fe8f9d43cb2d3d42c47308b4bb6df4330588 HEAD
```

The implementation base is `5ce5fe8f9d43cb2d3d42c47308b4bb6df4330588`. The branch adds `docs/content.md` above that base. If Git is available, verify that the only changed path since that commit is docs/content.md. If code differs, use the pinned source if available and record the discrepancy. For an archive without history, record that the base could not be independently verified. Keep the assignment document out of the deliverable.

Read source, edit files and package the result. Compilation, formatting, linting, tests and interoperability checks are unavailable here. Mark all execution **UNRUN**. Use static review to check signatures, imports, ownership, platform guards, error paths and test expectations. Return the ZIP locally. Leave remote refs untouched.

Work from the checkout and your own knowledge of the formats. Write original code without copying third-party implementations. Keep input and output to memory and ordinary regular files. All filesystem construction takes place inside image files. Exclude device access, discovery, mounts, physical media, privilege changes, credentials and external services. Preserve the existing safety checks and platform boundaries. Use the existing workspace dependencies and safe Rust for new code.

## 1. Serialize a complete split WIM set

Read `image/src/{lib,wim,iso,fat32}.rs`, the WIM unit tests and `image/tests/{iso,fat32}.rs`. Start with a new output module and focused exports. Keep the first stage independently usable with a seekable WIM source and a memory or regular-file destination.

Provide one public entry point that accepts `Read + Seek`, a maximum number of bytes per part, a caller-supplied shared split GUID and a destination that can stage, finish and abandon parts. Include cancellation and progress hooks with a simple default path. Return a useful manifest with names, exact lengths, part numbers and total bytes. Document ownership, source stability, cursor restoration and which failures leave staged output. Include a concrete regular-file output path that creates a fresh set without clobbering any existing file.

Use `plan_wim_split` as the layout authority. Prefer an opaque validated plan or an internally generated plan. If accepting mutable public `WimSplitPart` values, compare the entire set against a fresh canonical plan before writing. Validate source descriptors and the complete destination layout before opening the first part. Check each lookup index exactly once, source bounds and overlap, contiguous one-based numbering, shared count, unique names, whole-resource placement, first-part metadata, boot linkage, exact byte budgets and checked offsets. Reject malformed or unsupported inputs with actionable errors. Keep validation bounded by the existing placement and part limits.

Implement the actual binary format.

- Encode the 208-byte little-endian header. Preserve version, compression settings, chunk size and image count as required by the supported format. Set the common GUID and planned part fields. Document the GUID byte convention and reject invalid identifiers. Validate reserved fields and zero reserved output bytes.
- Encode all four resource descriptors with checked 56-bit stored lengths, flag bytes, offsets and original sizes. Represent absent resources canonically. Use the planned spanned flag and boot fields. For a single part retain the relocated boot descriptor and index. For multiple parts clear both boot fields and retain all image metadata in part one.
- Write payloads in `resources_in_destination_order` using `visit_resource_bytes`. Preserve stored compressed bytes, metadata and chunk tables exactly. Emit local 50-byte records in `visit_lookup_records` order. Relocate the descriptor and set the containing part number at bytes 24..26. Preserve reference counts and hashes at bytes 26..50. Keep lookup order distinct from physical order.
- Write stored XML to each planned location with `visit_xml_bytes`. The default planner structurally checks source integrity and drops its table. Make that policy explicit. Reject plans requiring new integrity digests before output. Keep `plan_wim_split_with_integrity` functional. Reject unsupported versions, already split inputs, incompatible flags and unsupported resource layouts.
- Use `install_filename` for `install.swm`, `install2.swm` and subsequent names. Specify the single-part behavior explicitly. Enforce the limit even when a single resource or the first part's metadata cannot fit. Check the actual byte count at every section boundary and at finalization.

Stream in bounded chunks. Keep memory proportional to capped metadata and fixed buffers. Avoid a full WIM, part or ISO copy in memory or temporary storage. Handle short reads and writes, interruption, zero writes, early EOF, cancellation, flush and finalization errors. Count accepted bytes exactly once for progress. Report completion only after successful publication. Stop on the first failure, abandon owned staging and surface any cleanup failure. Restore the original source position on success and error, including a nonzero starting position. Handle restoration failure explicitly.

## 2. Integrate ISO and FAT32

Provide an end-to-end public API for a seekable ISO and an exclusively controlled, distinct regular file containing a formatted FAT32 partition at a byte offset and capacity. Support contiguous and multi-extent installs through `find_windows_install_wim_extents` and `IsoFileExtents::reader`. Use logical WIM offsets throughout. Restore the outer ISO cursor on every exit. Keep existing extraction APIs compatible.

Offer explicit split output at a caller-selected limit and an automatic installation path that copies a fitting `INSTALL.WIM` unchanged and splits an oversized installation. Document the selection rule. Enforce the FAT32 maximum of 4,294,967,295 bytes per file. Use a practical default below that ceiling. Preflight the source, the complete set and the destination together.

- Reuse the existing geometry, append-mode, FAT mirror, FSInfo, tree and allocation checks. Validate the partition range, free cluster run and all directory slots before mutation. Account for each part's separate cluster rounding, a possible new `SOURCES` directory, dot entries, deleted slots and the end marker. Check aggregate arithmetic and exact-fit cases.
- Encode every planned name as uppercase ASCII 8.3. Reject the entire set if a name cannot be represented, including `INSTALL10.SWM`. Detect duplicate and conflicting names, aliases, stale split siblings and existing `INSTALL.WIM` under the same directory. Preserve unrelated contents such as `BOOT.WIM`. Respect the current single-cluster directory limit.
- Add a focused batch primitive if needed. `allocate_fat32` changes allocation metadata immediately. Stage the complete set in validated free space with bounded positional writers. Publish only after every part succeeds. Prepare a new directory before linking it into the root. For an existing directory prepare the full updated directory image before publishing. Keep both FATs and both FSInfo copies consistent. Preserve all bytes outside the partition.
- Make preflight failures byte-preserving. On failed payload transfer or cancellation leave the original allocation and directory metadata usable for retry. Unreferenced bytes in free clusters are acceptable. Design recovery for partial metadata writes, including short writes in a directory sector. Retain bounded recovery information or use a transactional staging strategy. Distinguish recovered errors from an uncertain destination requiring disposal. Explain the limits of in-place recovery and power-loss guarantees. Test the actual commit and recovery paths.

## 3. Connect the CLI

After the library stages, add a coherent regular-file workflow to `cli/src/main.rs` with focused modules as needed. Provide a read-only plan command and a command that produces a new FAT32 image from an ISO. A direct WIM-to-directory command is useful if the regular-file sink is ready. Choose consistent syntax and document concrete examples, byte units, GUID input and defaults.

Use `args_os` for paths, checked numeric parsing and explicit file-type checks. Refuse existing output paths, symlinks, special files and source aliases. Create new output exclusively. Keep failures from exposing a successful-looking partial image. Preserve the existing version, size and Linux list behavior. Update usage expectations in `cli/tests/commands.rs` and test exit codes, stdout and stderr. Use the library implementation for both planning and writing.

If the core workflow is complete, add an optional image-building path that also extracts the existing UEFI x64 loader and boot WIM. Describe exactly which files are included. A complete Windows installation tree requires additional files. Avoid claims about bootability.

## 4. Include tests with each stage

Write runnable Rust tests using deterministic fixtures, in-memory streams and temporary regular files. Use independent expected bytes and a small test-side decoder. The existing single-source lookup validator rejects split layouts, so inspect each part's records directly. Distinguish synthetic layout fixtures from valid Windows images.

- Cover one, two and three or more parts, mixed compressed and uncompressed resources, multiple images, metadata order, boot index, absent descriptors, shared GUID, XML replication, exact file lengths and lookup hashes. Include a hand-checked golden output. Exercise exact limits and both neighboring values. The existing ISO fixture gives 346 bytes at limit 346, parts of 276 and 286 at limits 345 and 286, and rejection at 285.
- Exercise malformed and forged plans, out-of-range indices, duplicate placements, gaps, overlap, unsupported flags, invalid GUIDs, reserved bytes, overflow, impossible metadata and unsupported integrity output. Assert zero destination opens for rejected preflight.
- Inject short I/O, repeated interruption, zero writes, truncation, seek and restoration failures, cancellation, late part failure, flush failure and cleanup failure. Assert event order, progress, abandoned parts, cursor position and retry behavior. Use sparse or virtual streams to exercise large limits with small allocations.
- Compare output bytes from contiguous and fragmented ISO sources, including boundaries inside WIM headers, payloads, lookup records and XML. Test missing, ambiguous and malformed ISO paths.
- Independently inspect FAT chains, both mirrors, FSInfo, directory entries, file sizes and payloads. Test existing and absent `SOURCES`, exact space and one cluster short, exact slots and one slot short, conflicting names, part 10, partition guards and injected failure at each metadata publication step. Verify retry after recovery and explicit failure when recovery itself fails.
- Add CLI integration tests for successful plans and new images, invalid inputs, existing destinations and cleanup after failure. Preserve existing regression coverage.

## 5. Continue with complete, independently applicable extensions

Once stages 1–3 have their tests, use remaining time for these changes in order. Deliver code and tests for each completed extension. Keep intermediate snapshots so the first three stages can land even if later work needs revision. Do not let an uncertain format detail compromise an earlier stage.

1. **Complete supported installation trees.** Add a bounded recursive ISO inventory, then a deterministic extraction plan and streaming executor. Preserve nested setup, boot, EFI, sources, language and support files. Replace only the selected oversized install image. Check path depth, total entries, sizes, cycles, duplicate extents, case collisions, version suffixes, invalid characters, path traversal, ambiguity and unsupported links. Never join untrusted ISO paths to host paths. Reject unsupported namespaces explicitly. Include fixtures for a valid full miniature tree and a failure late in traversal with unchanged output.
2. **Expand FAT32 coverage.** Add checked multi-cluster directory growth and long filenames with stable short aliases, ordinal order, UTF-16 validation, terminators and checksum tests. Include a case crossing a directory cluster boundary, collisions with existing aliases and rollback after an injected short write. Only in this extension relax the earlier 8.3 rejection for part 10. Keep strict-mode rejection tests and add successful long-name round trips. Reject ambiguous paths before allocation.
3. **Build whole disk images in files.** Compose the existing partition builders and FAT32 formatter with the extraction plan. Support explicit GPT or MBR selection, aligned offsets, partition bounds, correct EFI typing where applicable, backup GPT and guard regions. Add a read-only inspection command and independent byte-level tests including corrupt backup headers, undersized images and cancellation. For an isohybrid raw copy use the writer pipeline with a new regular file and read-back verification. Report the selected mode and reason. Never silently interpret an unknown format as a Windows installer.
4. **Make the CLI usable end to end.** Share a typed operation plan, progress events and cancellation across CLI and library. Separate machine output from human progress. Test phase transitions, unknown totals, zero elapsed time, cancellation during finalization, flush failure, invalid flags, non-Unicode paths where supported, no-clobber races and offline help. On Windows reject reserved device names, alternate data streams, device namespaces and reparse-point hazards. Fail closed if safe file creation cannot be established. Do not promise atomic publication across unrelated files.
5. **Finish remaining independent product work where feasible.** Implement and test a UI-independent Rust state machine for source selection, target refusal, confirmation, progress, cancel, verify and retry. Prevent stale confirmation after target identity or capacity changes. Add a separate Slint front end only if dependencies are already available and compatible. Keep all platform interactions behind injected fakes. Add concise CLI examples, a Linux package file manifest and a human-only testing checklist with explicit unverified items. No packaging execution, release, deployment or device backend. Record remaining work on optional Linux persistence, archive support and performance as gaps if outside the available dependencies.

For every stage, trace an ordinary success, malformed input, insufficient space, mid-write failure and cancellation from entry point to cleanup. Preserve existing failing tests and fix the implementation. No fabricated compatibility, performance or test results. Put a table of completed, partial and deferred stages in the handoff. Identify every changed path and the earliest stage that needs it. Include complete intermediate files for later stages too. Keep verification commands as instructions for the receiving maintainer only.

## ZIP handoff

Return `flintusk-wim-output.zip` with these entries at the archive root.

- `BASE.txt` containing the full pinned SHA on one line.
- `source/` containing complete final versions of every new or changed file at its repository-relative path. Include tests and required build metadata. The overlay must work independently of patch files.
- `MANIFEST.md` listing files, stage dependencies, API contracts, supported inputs, limitations and any unfinished work. Identify changes to existing behavior. Give an ordered application recipe for each stage.
- `patches/01-wim-output.patch`, `patches/02-iso-fat32.patch` and `patches/03-cli.patch` if you can produce reliable incremental patches. Each stage should include its tests and apply in order from the pinned base. If patches are unavailable, include complete intermediate versions of shared files under `stages/01/` and `stages/02/` so the library stages can be reviewed separately.
- `VERIFY.md` marked **UNRUN** with exact local commands, expected outcomes, known uncertainties and a reproducible interoperability recipe. Include `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`, `cargo test --workspace --locked --offline` and `cargo check --workspace --all-targets --locked --offline --target x86_64-pc-windows-gnu`. Give focused commands for the new tests. Show how to generate a valid small WIM using wimlib, run the new output path, verify the complete split set, join it and compare extracted file contents against the original. Include the exact part-reference pattern and any prerequisites. Keep verification confined to temporary regular files.

Use ordinary relative archive paths. Exclude repository history, symlinks, executables, build products, vendored packages, large binary fixtures, private information and transcripts. Before packaging, trace the main operation from public entry point through the final bytes and verify by inspection that every referenced file and test is present.
