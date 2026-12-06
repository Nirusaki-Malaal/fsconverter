# Filesystem image converters

## NTFS to ext4

Build the reverse converter on Linux with Rust 1.89 or newer. It requires `debugfs`, `ntfs-3g`, `ntfsinfo`, `ntfsfix`, `ntfs-3g.probe`, `fusermount3`, GNU `cp`, and e2fsprogs with support for `mkfs.ext4 -d` and `-E no_copy_xattrs`. The process needs permission to mount an NTFS image through FUSE. Depending on the system, this may require running the built binary with `sudo`.

```bash
cargo build --release --locked --bin ntfs-to-ext4
./target/release/ntfs-to-ext4 source.ntfs.img converted.ext4.img
```

The source must be a regular image of a single NTFS volume. Keep it offline and unchanged during conversion. The converter checks NTFS volume flags and runs `ntfsfix -n`. It uses the driver’s read-write shutdown probe on a temporary clone to detect hibernation and pending journal recovery. This can require space for another copy of the source. It then mounts the original read-only and publishes a new ext4 image after `e2fsck -fn` succeeds. If the destination exists, the command fails. Use `--size-mib` to override the default size of the source image rounded up to MiB, plus 12.5% rounded up and 64 MiB. Compressed NTFS data may need extra room after decompression. Use `--label` to supply an ext4 label of up to 16 bytes.

The converter preserves the four NTFS timestamps at their original precision when ext4 can represent them. It verifies the restored timestamp fields and directory entries before publication. The converter copies the file tree exposed by ntfs-3g, including regular files, directories, hard links, and Interix-style POSIX symlinks exposed by the driver. It can preserve sparse storage. Windows ACLs and NTFS-specific metadata do not carry over. An explicit `--user-mapping FILE` lets ntfs-3g translate Windows SIDs to Linux ownership and modes for the ext4 copy. The converter rejects detected alternate data streams, native NTFS reparse points, offline placeholders, encrypted entries, special files, and names that exceed ext4’s filename limit.

## ext4 to NTFS

The forward converter requires 4 KiB ext4 blocks and `mkfs.ntfs`. With `--commit`, it also uses `e2fsck`, GNU `cp`, `ntfsinfo`, and `ntfsfix`. It refuses to commit when symlinks or special files would be omitted unless you pass `--allow-skipped`. The dry run reports those entries. Forward commit also requires `--allow-lossy-metadata` for inodes with extended attributes, non-root ownership, or POSIX modes beyond the common directory and file defaults. The forward converter retains ext4 timestamp epochs and converts subsecond times to NTFS’s 100 ns resolution. Names with Windows-reserved characters, trailing dots or spaces, reserved device names, and NTFS case collisions receive deterministic new names stored in the Win32 namespace. Legal names take priority, and the converter keeps names within 255 UTF-16 units. It reports paths that need long-path-aware Windows applications and rejects paths beyond the extended path limit. It also rejects invalid UTF-8 filenames or more than 1,024 names for one inode before publishing.

Start with the default read-only scan. Commit takes an exclusive advisory lock, runs `e2fsck -fn` on the source, copies or reflinks it to a private sibling directory, converts the copy, checks its NTFS volume flags and runs `ntfsfix -n`, and flushes the image before replacing the original pathname. It flushes the parent directory before reporting success. A commit requires an offline regular image with one hard link. Raw block devices are available for dry runs. Staging can require space for another image.

The Linux NTFS checks cover basic NTFS structures. Windows `chkdsk` can perform a more complete NTFS check.

Pass `--verify-data` to compare every converted regular file byte for byte before publication. In the forward direction, this option requires `--commit` and enough permission for a read-only FUSE mount.

Both tools require a local destination filesystem that supports atomic rename and durable file and directory sync. Shut down and detach any VM, loop device, or other writer using the source image first. The converters also reject images attached to a Linux loop device. Advisory locks coordinate these converters. Other applications can still ignore them. A forced stop can leave an unpublished temporary image or a read-only FUSE mount. When no converter is running, unmount any leftover `ntfs-to-ext4-*` mount with `fusermount3 -u`, then remove its temporary directory and any abandoned `.ext4-to-ntfs-*` or `.ntfs-to-ext4-*` staging directories.

```bash
cargo run --release --locked --bin ext4-to-ntfs -- source.ext4.img
```

## Stress tests

Run against release binaries on a Linux system that can mount test NTFS images with FUSE. The suite needs Python 3.11 or later, the converter dependencies above, and `ntfsresize`, `ntfscat`, `mkntfs`, and `debugfs`.

```bash
cargo build --release --locked
python3 tests/stress.py --binaries target/release
```

Use `--workers`, `--rounds`, `--interruptions`, and `--files` to scale the tests. Pass `--files 0` for race, interruption, and input-validation checks without building the large fixture. Use `--work-dir` to select a local filesystem with room for the test images.

The focused compatibility suite exercises timestamp conversion, Windows names, mapped ownership, hibernation and damaged journal fixtures, reparse points, and publication errors. It requires `lowntfs-3g`, a C compiler, `setfacl`, and `setcap`, and its ownership and capability fixtures need sufficient local permissions.

```bash
python3 tests/compatibility.py --binaries target/release
```
