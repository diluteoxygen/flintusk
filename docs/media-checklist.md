# Manual media checklist

Use only an isolated temporary
directory, ordinary files, generated inputs and fake target snapshots.
Never mount a file, use a device path or run a privileged operation.

- [ ] Run offline workspace checks, including the Windows GNU compile gate.
  Confirm offline `--help`, `--version` and unchanged raw `size` behavior.
- [ ] Compare `plan` and `image` stdout for a small generated ISO with
  contiguous and fragmented `SOURCES/INSTALL.WIM`. Confirm `--progress`
  affects stderr only. Check `--boot` and `--tree` against the input list.
- [ ] Check an explicit split with an independent WIM reader, including
  the entire reference set, a join and byte comparisons after extraction.
  Synthetic layout fixtures alone cannot establish interoperability.
- [ ] Decode the FAT chains, both mirrors, FSInfo copies, directory slots
  and cluster padding with an independent read-only file parser. Compare
  strict 8.3 rejection of part ten with long-name mode. Check aliases.
- [ ] Compare `inspect` with an independent partition parser. Check alignment,
  types, bounds, both GPT arrays and header checksums. Corrupt a backup in
  a disposable copy; expect an error, no modification and no success line.
- [ ] Compare a generated hybrid with its verified output. A plain ISO or
  unrecognized file must fail in `hybrid` mode, with no published output.
- [ ] Request cancellation via a separate empty flag file, exercise low
  capacity and existing destinations, and confirm no partial output appears
  as a success. Discard uncertain in-place images; retry recovered cases only.
- [ ] With fakes, replace, resize, rename and withdraw a target after
  confirmation. Require a new selection or confirmation and verify refusals,
  cancellation acknowledgment, read-back failure and stale attempt handling.
- [ ] Review the [package layout](linux-package.md) and compare two
  independent packages before release. Check refusal
  text and disabled actions using a simulated target.

## Independent installer round trip

On a separate authorized Linux integration host use Bash, Python 3.9+,
genisoimage, mtools and wimlib already installed. Use a new private working
directory with no symlinks, on a hard-link-capable filesystem. Put a
reviewed `flintusk` binary on PATH. Record the following versions with
all command output. This tests regular files only; `mcopy -i` selects the
unpartitioned FAT32 **file** directly. No loop mapping or mount is needed.

```bash
set -euo pipefail
umask 077
flintusk --version
wimlib-imagex --version
genisoimage --version
mcopy -V
python3 --version
mkdir tree
python3 -c '
from pathlib import Path
from random import Random
r = Random(42)
for i in range(3):
    Path(f"tree/file{i}.bin").write_bytes(r.randbytes(1048576))
Path("tree/repeat.bin").write_bytes(b"Flintusk" * 32768)
'
for mode in none XPRESS LZX; do
    mkdir -p "$mode/iso/SOURCES" "$mode/parts"
    (
        cd "$mode"
        wimlib-imagex capture ../tree iso/SOURCES/INSTALL.WIM Test \
            --compress="$mode" --threads=1
        wimlib-imagex verify iso/SOURCES/INSTALL.WIM
        genisoimage -iso-level 1 -o input.iso iso
        id=$(python3 -c 'import uuid; print(uuid.uuid4().hex)')
        flintusk split iso/SOURCES/INSTALL.WIM standalone 1500000 "$id"
        id=$(python3 -c 'import uuid; print(uuid.uuid4().hex)')
        flintusk plan input.iso "$id" --capacity 1073741824 --split 1500000
        flintusk image input.iso volume.img 1073741824 "$id" --split 1500000
        flintusk inspect volume.img
        mcopy -i volume.img '::/SOURCES/*.SWM' parts/
        for file in parts/*; do
            if [[ $file != "${file,,}" ]]; then mv -n "$file" "${file,,}"; fi
        done
        for set in standalone parts; do
            test -f "$set/install2.swm"
            wimlib-imagex verify "$set/install.swm" --ref="$set/install[2-9].swm"
            wimlib-imagex join "$set.wim" "$set"/install*.swm
            wimlib-imagex verify "$set.wim"
            wimlib-imagex extract "$set.wim" 1 --dest-dir="$set-out" --no-acls
            diff -r -- ../tree "$set-out"
        done
    )
done
```

Expect multiple parts (at most nine for this fixture), a valid joined
image and no differences in either extracted tree for each codec.
Inspect any rejected input or failed verification before proceeding;
never substitute a real installer. Use virtual extents for >4 GiB tests.

## Outside this check

Bootability and installation on real firmware, removable-media behavior,
unplug and power-loss recovery, actual device identity and permission checks,
Windows device support, package installation and measured hardware performance
are all **unverified**. They require separate review and authorization; this
checklist does not enable or instruct physical writes. Optional Linux
persistence, expanded streaming archive workflows and direct-I/O or hashing
tuning also remain open. Existing raw stream support does not make an encoded
archive a seekable ISO or WIM input for these commands.
