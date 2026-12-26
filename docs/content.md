# Flintusk Windows media implementation

Deliver a working Rust implementation and its tests in one ZIP. Start with the complete WIM serializer, connect it to the ISO and FAT32 code, then expose the workflow through the CLI. Spend the available time on code, fixtures and failure handling. The acceptance case is a fragmented ISO containing a large `SOURCES/INSTALL.WIM` that becomes a complete, independently readable set of split files in a regular FAT32 image.

## Checkout and working limits

Use this public branch for the assignment.

```sh
git clone --single-branch --branch assignment/windows-media https://github.com/diluteoxygen/flintusk.git
cd flintusk
git rev-parse HEAD^
git diff --name-only HEAD^ HEAD
```

The implementation base is `5ce5fe8f9d43cb2d3d42c47308b4bb6df4330588`. The branch adds `docs/content.md` above that base. Check the parent and the changed paths before starting. If the branch has moved, use the pinned source from the checkout and record the discrepancy. Keep the assignment document out of the deliverable.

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

## ZIP handoff

Return `flintusk-wim-output.zip` with these entries at the archive root.

- `BASE.txt` containing the full pinned SHA on one line.
- `source/` containing complete final versions of every new or changed file at its repository-relative path. Include tests and required build metadata. The overlay must work independently of patch files.
- `MANIFEST.md` listing files, stage dependencies, API contracts, supported inputs, limitations and any unfinished work. Identify changes to existing behavior. Give an ordered application recipe for each stage.
- `patches/01-wim-output.patch`, `patches/02-iso-fat32.patch` and `patches/03-cli.patch` if you can produce reliable incremental patches. Each stage should include its tests and apply in order from the pinned base. If patches are unavailable, include complete intermediate versions of shared files under `stages/01/` and `stages/02/` so the library stages can be reviewed separately.
- `VERIFY.md` marked **UNRUN** with exact local commands, expected outcomes, known uncertainties and a reproducible interoperability recipe. Include `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`, `cargo test --workspace --locked --offline` and `cargo check --workspace --all-targets --locked --offline --target x86_64-pc-windows-gnu`. Give focused commands for the new tests. Show how to generate a valid small WIM using wimlib, run the new output path, verify the complete split set, join it and compare extracted file contents against the original. Include the exact part-reference pattern and any prerequisites. Keep verification confined to temporary regular files.

Use ordinary relative archive paths. Exclude repository history, symlinks, executables, build products, vendored packages, large binary fixtures, private information and transcripts. Before packaging, trace the main operation from public entry point through the final bytes and verify by inspection that every referenced file and test is present.
