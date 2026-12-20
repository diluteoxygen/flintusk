# Raw image throughput

Linux 7.0.0-44-generic, Core i3-1125G4 (8 logical CPUs), Samsung
MZVLQ256HAJD-000H1 NVMe with ext4, Rust 1.96.0. Run from the repository
on the filesystem under test.

```sh
cargo build --release -p flintusk-writer --example bench
export RAYON_NUM_THREADS=2
for trial in 1 2 3; do
    target/release/examples/bench /dev/shm
    target/release/examples/bench .
done
```

Each run generates a 256 MiB regular file from BLAKE3 XOF output. Reads of
this source are buffered. Fresh regular file targets use O_DIRECT with 4 KiB
alignment. On tmpfs, data stays in memory. No USB device was tested.

The baseline times a dd subprocess using `bs=4M oflag=direct conv=fsync`,
then reads the result sequentially in 4 MiB blocks and checks BLAKE3 on
one thread. Writer time includes source hashing and sync. Verification
overlaps read-back with parallel BLAKE3. Depth counts reusable 4 MiB
buffers, with one synchronous device operation at a time. A two-entry
io_uring setup probe returned EPERM here, so no ring timings are available.

Median MiB/s over three runs on 2026-12-20, with two Rayon workers.

| Method | ext4 write | ext4 verify | tmpfs write | tmpfs verify |
| --- | ---: | ---: | ---: | ---: |
| dd + sequential check | 95.6 | 1046.2 | 1101.2 | 1532.9 |
| Depth 1 | 91.5 | 1107.2 | 960.4 | 1904.9 |
| Depth 2 | 106.4 | 1059.1 | 1282.2 | 2513.2 |
| Depth 4 | 105.6 | 1199.7 | 1343.1 | 2871.5 |

Depth 4 is the default for its read-back results and tmpfs writes.
The ext4 write rates at this depth ranged from 73.4 to 119.2 MiB/s.
In the second ext4 trial dd reached 107.7 MiB/s versus 105.6 at depth 4.
Thread count matters too. In an initial tmpfs run with the default Rayon
pool, depth 4 wrote at 721.9 MiB/s versus 846.3 for dd. The library
leaves pool sizing to the caller.
