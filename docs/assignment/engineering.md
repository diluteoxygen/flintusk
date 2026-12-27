# Engineering contracts

## P0. Exclude competing access before the first byte

Start in `platform/src/linux/open.rs` at `LinuxDevices::select_usb`, `UsbTarget::acquire` and `open_exclusive`. Follow the evidence from `linux.rs` and `linux/sysfs.rs`. Read the existing tests around the mock opener. The reviewed failure is an unmounted USB disk with no mount, swap or holder entry, but an ordinary nonexclusive raw writer already holding the disk or a child partition. Requesting an exclusive claim alone does not prove that no such writer exists.

Write the regression first. Model an apparently idle disk and a separate writable handle. Include a writer arriving while authorization is pending. The current mock skips the production request construction. Extract that construction into a testable path shared by real and fake transports. Assert destination, object identity, interface, method, mode, option type, exclusive and close-on-exec flags. Mutating the actual options must break a test.

- Keep the unprivileged zbus UDisks2 Block.OpenDevice descriptor handoff. Never reopen a device by path or fall back to privileged commands. Preserve USB, whole-disk, mount, swap, holder, system, removable, read-only and ignore checks. Reject incomplete evidence, unreadable relationships and ambiguous mappings.
- Model busy, unknown and idle separately. Cover the disk and all partitions by stable identity, including aliases. Explain what mechanism actually prevents competing access during the transfer. A process list, scan of visible descriptors, lock file or advisory lock alone is insufficient. Missing permissions cannot mean idle. Do not promise protection against a privileged adversary.
- Revalidate before acquisition and after a delayed authorization. Compare the opened descriptor to the selected block object, device number, capacity and disk generation. Reject recycled names, changed labels, new mounts and stale descriptors. Keep the valid handle through verification. Drop it on every exit path.
- If the required exclusion cannot be guaranteed on a platform, implement the safe refusal and the evidence interface. Keep real writing disabled there, with an actionable reason. Deliver the complete fake-backed success path and identify the smallest outstanding platform prerequisite. Never weaken a guard to make the demo pass.

## P1. One workflow for two operating systems

Read `core/src/lib.rs`, `core/src/confirmation.rs`, `platform/src/lib.rs`, `writer/src/workflow.rs`, `writer/src/pipeline.rs` and `cli/src/flash.rs` together before defining new types. Reuse `Device`, `Confirmation`, `DeviceEnumerator`, `RawDevice`, `WriteFlow` and `write_image` where suitable. Keep native handles private to platform modules. Expose an owned capability that can be consumed once after confirmation. Do not let a plain path or a stale UI row authorize a write.

Selection must resolve exactly one eligible removable USB disk. Display identity, label and exact decimal size. Require the user to re-enter size and label. Reject blank, truncated, misleading, duplicate or ambiguous data. Cancellation before acquisition must never request write access. Invalidate prior confirmation after changed selection, source, capacity, identity or device state. Handle noninteractive input safely. No unattended force option.

### Linux and shared transfer

- Open the source once through the existing safe regular-file logic. Keep the same handle from inspection through verification. Reject links, special files, source-on-target hazards, source replacement, mutation, size overflow and truncated or oversized input. Recheck after prompts. Preserve the existing narrow raw-image policy unless a new mode has independent validation.
- Validate logical and physical sector constraints, alignment, final padding and capacity before transfer. Distinguish bytes of input, logical output, physical writes and verified range. Never silently truncate or wipe the tail. Account for stale backup partition metadata and explain or refuse unsafe layouts.
- Replace the fixed false cancellation token in the prototype with a real shared cancellation path. Check cancellation between bounded operations including verification. Close queues and join workers on failure. Handle partial reads, short writes, zero progress, interrupted I/O, sync failure, seek failure, disconnect and slow consumers. A failed progress display cannot convert an incomplete write to success.
- Preserve bounded buffers, BLAKE3 verification, sync before read-back and deterministic error propagation. A successful copy without successful read-back is incomplete. Maintain monotonic per-phase progress, honest unknown totals and ETA. Distinguish cancellation before writing from a partially modified target. A retry starts with fresh selection and confirmation.
- Keep `list`, `size`, `plan`, `image`, `split`, existing inspection commands and help compatible. Preserve existing output and exit contracts. Keep machine-readable output separate from diagnostics.

### Windows native backend

Implement real Windows production code behind target gates, with narrow wrappers that can be replaced by pure fakes. Keep non-Windows builds free of Windows runtime dependencies. Use established bindings already available where practical. Document each unsafe call's buffer, lifetime and ownership requirements.

1. Discover physical disks and map every volume extent to disk identities. Determine transport, removable status, writable state, geometry, capacity, system and boot membership. Check volume use, including mounted volumes without drive letters. Reject ambiguous multi-disk mappings, inaccessible evidence, fixed drives, system or recovery disks and active pagefile targets. A USB bus alone is insufficient.
2. Revalidate after confirmation. Keep the target tied to stable hardware and media identity across reenumeration. Guard against recycled disk numbers, changed media and surprise removal. Do not rely on a drive letter or display model.
3. Implement exclusive access with lifetime-bound handle ownership, safe permission errors and deterministic release of partial acquisitions. Never silently dismount, offline, format or elevate. Refuse mounted or busy devices. If documented safe locking cannot be achieved under the available permissions, return a refusal.
4. Implement the existing read, write, seek and sync contract with checked 64-bit offsets, appropriate sector alignment, flush and read-back. Close resources exactly once. Test fake native responses, error translation and handle cleanup without contacting Windows storage APIs.
5. Run both backends through the same policy and writer fixtures. A GNU target check is compile evidence only. Native Windows build, execution and hardware validation are separate statuses.

## P2. Media and user experience

Use `image/src/install.rs`, `iso/`, `partition/`, `fat32/`, `wim/`, `regular.rs`, `writer/src/media.rs` and `cli/src/media.rs`. Preserve the existing division between planning, regular-file creation, publication and raw transfer. Do not reinterpret every ISO as a raw boot image.

- Separate detected hybrid images from extraction workflows. Reject unsupported layouts before creating output. Respect MBR and GPT limits, backup structures, FAT32 geometry and both allocation tables. Validate directory traversal, Unicode and case collisions, fragmented extents, malicious lengths and occupied outputs.
- Preserve the UEFI boot path and Windows installer layout. Exercise a virtual installer beyond 4 GiB without allocating a giant file. Validate every SWM name, GUID, index, lookup and size limit. Retain zero-reference metadata without changing image numbering or boot selection. Cover uncompressed, XPRESS and LZX where supported. Reject unsupported compression explicitly.
- Keep publication race-safe. On cancellation or failure remove only owned temporary files. Never overwrite a competing file. Report uncertain state when rollback fails. Do not hide limitations of exFAT, NTFS, ESD, persistence or boot firmware behind a success message.
- Keep streaming decompression file-backed until size bounds, final trailer integrity and source identity are proven for a destructive target. Include corrupt and truncated concatenated streams. Preserve bounded memory and avoid temporary full-size decompressed images.
- Build a shared desktop application with Slint unless a concrete blocker is recorded. Use the same refusal logic, target confirmation and writer state as the CLI. Support keyboard navigation, clear focus, readable refusal details, hotplug invalidation, disabled unsafe actions, progress, cancellation and a distinct verification result. Keep blocking I/O off the UI thread. Never repaint a stale attempt as the current result.
- Provide Linux Debian and AppImage build definitions and a Windows portable distribution path. Keep packaging reproducible and unsigned unless the owner later signs it. Check installed help, icons, relative documentation links and license files. Do not bundle private material or assignment files. Do not install or publish anything.

## P3. Measurement

Add a repeatable file-only benchmark harness and document workload, buffer size, queue depth, cache assumptions, filesystem, hardware and verification cost. Use a dedicated temporary directory and reject nonregular targets. Leave measurements pending if execution is unavailable. No claims of superiority without reproducible numbers. Prioritize correctness over optional direct I/O or asynchronous optimizations.
