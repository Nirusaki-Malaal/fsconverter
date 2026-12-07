# Filesystem image converters

## NTFS to ext4

Build the reverse converter on Linux with Rust 1.89 or newer. It requires `blkid`, `debugfs`, `ntfs-3g`, `ntfsinfo`, `ntfsfix`, `ntfs-3g.probe`, `fusermount3`, GNU `cp`, and e2fsprogs with support for `mkfs.ext4 -d` and `-E no_copy_xattrs`. The process needs permission to mount an NTFS image through FUSE. Depending on the system, this may require running the built binary with `sudo`.

```bash
cargo build --release --locked --bin ntfs-to-ext4
./target/release/ntfs-to-ext4 source.ntfs.img converted.ext4.img
```

The source must be a regular image of a single NTFS volume. Keep it offline and unchanged during conversion. The converter checks NTFS volume flags and runs `ntfsfix -n`. It uses the driver’s read-write shutdown probe on a temporary clone to detect hibernation and pending journal recovery. This can require space for another copy of the source. It then mounts the original read-only and publishes a new ext4 image after `e2fsck -fn` succeeds. If the destination exists, the command fails. Use `--size-mib` to override the default size of the source image rounded up to MiB, plus 12.5% rounded up and 64 MiB. Compressed NTFS data may need extra room after decompression. The source volume label is preserved if it fits ext4. Use `--label` to override it with a label of up to 16 bytes.

The converter preserves the four NTFS timestamps at their original precision when ext4 can represent them. It verifies the restored timestamp fields, directory entries, link identities, and regular file sizes before publication. The converter copies the file tree exposed by ntfs-3g, including regular files, directories, hard links, and Interix-style POSIX symlinks exposed by the driver. It can preserve sparse storage. The NTFS read-only, hidden, and system bits are saved in `user.ntfs.dos_attributes`. Read-only regular files lose write permission on the Linux image. Windows ACLs are not copied. An explicit `--user-mapping FILE` lets ntfs-3g translate Windows SIDs to Linux ownership and modes for the ext4 copy. The converter rejects detected alternate data streams, native NTFS extended attributes, reparse points, offline placeholders, encrypted entries, special files, and names that exceed ext4’s filename limit.

## ext4 to NTFS

The forward converter requires 4 KiB ext4 blocks and `mkfs.ntfs`. With `--commit`, it also uses `e2fsck`, GNU `cp`, `ntfsinfo`, and `ntfsfix`. It refuses to commit when symlinks or special files would be omitted unless you pass `--allow-skipped`. The dry run reports those entries. Forward commit also requires `--allow-lossy-metadata` to discard ext4 preallocation, extended attributes, non-root ownership, non-default POSIX modes, or synchronous-write, immutable, append-only, no-atime, no-dump, journal-data, and directory synchronous-update inode flags. Enabled ext4 quota or project features and fs-verity integrity protection also require consent. Existing directories named `lost+found` are retained. The forward converter retains ext4 timestamp epochs and converts subsecond times to NTFS’s 100 ns resolution. Names with Windows-reserved characters, trailing dots or spaces, reserved device names, and NTFS case collisions receive deterministic new names stored in the Win32 namespace. Legal names take priority, and the converter keeps names within 255 UTF-16 units. The rename preview shows escaped, volume-relative paths on both sides, including renamed parent directories. It reports paths that need long-path-aware Windows applications and rejects paths beyond the extended path limit. It also rejects invalid UTF-8 filenames or more than 1,024 names for one inode before publishing.

The NTFS writer restores read-only, hidden, and system flags saved in `user.ntfs.dos_attributes`. Start with the default read-only scan. Commit takes an exclusive advisory lock, runs `e2fsck -fn` on the source, copies or reflinks it to a private sibling directory, converts the copy, checks its NTFS volume flags and runs `ntfsfix -n`, and flushes the image before replacing the original pathname. It publishes through the opened destination directory and flushes that directory before reporting success. If the destination directory was replaced during conversion, publication is refused. A commit requires an offline regular image with one hard link. Raw block devices are available for dry runs. Staging can require space for another image.

The forward converter supports ext4 `sparse_super2` backup placement and `bigalloc` allocation clusters. It expands each free ext4 allocation cluster into 4 KiB blocks for NTFS while protecting ext4 metadata until the staged conversion is ready.

The Linux NTFS checks cover basic NTFS structures. Windows `chkdsk` can perform a more complete NTFS check.

Pass `--verify-data` to compare every converted regular file byte for byte before publication. In the forward direction, this option requires `--commit` and enough permission for a read-only FUSE mount.

Both tools require a local destination filesystem that supports atomic rename and durable file and directory sync. Shut down and detach any VM, loop device, or other writer using the source image first. The converters also reject images attached to a Linux loop device. Advisory locks coordinate these converters. Other applications can still ignore them. A forced stop can leave an unpublished temporary image or a read-only FUSE mount. When no converter is running, unmount any leftover `ntfs-to-ext4-*` mount with `fusermount3 -u`, then remove its temporary directory and any abandoned `.ext4-to-ntfs-*` or `.ntfs-to-ext4-*` staging directories.

```bash
cargo run --release --locked --bin ext4-to-ntfs -- source.ext4.img
```

## Btrfs conversions

Use the `btrfs-converter` binary on an offline regular image containing one filesystem. It detects the source format and supports these directions:

| Direction | Implementation |
| --- | --- |
| ext4 to Btrfs | Native `btrfs-convert` on a staged image. Sources with 1 KiB or 2 KiB blocks, `inline_data`, or `bigalloc` use a verified file copy, as do targets below 112 MiB. |
| NTFS to Btrfs | Checked read-only NTFS import into a newly formatted Btrfs image |
| Btrfs to ext4 | Copy the current Btrfs file tree into a newly formatted ext4 image |
| Btrfs to NTFS | Verify an ext4 staging copy, then use the existing ext4-to-NTFS converter and its read-back check |

```bash
cargo build --release --locked
./target/release/btrfs-converter volume.img --to btrfs
sudo ./target/release/btrfs-converter volume.img --to btrfs --commit
sudo ./target/release/btrfs-converter volume.img --to ext4 --commit
```

Each commit replaces the image at its original pathname only after source checks, a file tree comparison, destination checks, and file sync. These commands require Linux Btrfs support, loop-mount permissions, `btrfs-progs`, `rsync`, and the dependencies of the other filesystem involved. Checking or preserving preallocation on the Btrfs routes requires `filefrag` from e2fsprogs. Keep enough host space for staging and any intermediate image. Use `--size-mib` for an explicit destination size and `--label` when the original label exceeds the destination format’s limits. The default invocation checks source compatibility without publishing. For NTFS sources, preflight runs the same shutdown probe on a temporary copy and checks for unsupported entries before reporting success.

The converter checks Btrfs structure and data checksums. It refuses pending tree logs, multi-device Btrfs images, and Btrfs sources with snapshots or subvolumes. The ext4 to Btrfs file-copy routes require `--allow-lossy-metadata` because the file copy assigns new creation and inode change times. For ext4 sources that support native conversion, use `--size-mib 112` or larger to select native conversion, subject to sufficient free space. The file-copy route refuses preallocated ranges that cannot be represented on a 4 KiB Btrfs allocation boundary. File-copy routes preserve regular data, hard links, POSIX symlinks where supported, and sparse storage. Between Linux filesystems they also copy ACLs and xattrs. The ext4 staging image uses `ea_inode` to store extended attribute values that exceed a single ext4 metadata block. When converting ext4 images with that feature to Btrfs, the converter restores ACLs and xattrs from the original image after native conversion. The converter increases the Btrfs metadata node size when needed and refuses attributes that exceed its maximum size. Restoring ACLs and xattrs can change inode change times. Conversions between Btrfs and ext4 preserve and verify unwritten preallocation, including reservations past the end of a file, while retaining sparse holes. Btrfs to ext4 also preserves all four inode timestamps and directory synchronous-update, synchronous-write, immutable, append-only, no-atime, and no-dump inode flags. Btrfs to NTFS restores all four timestamps on the ext4 staging image before converting them to NTFS timestamp precision. Both Btrfs export paths reject timestamps outside the ext4 range during preflight. ext4 to Btrfs preserves directory synchronous-update (`+D`) and requires `--allow-lossy-metadata` to drop the journal-data flag (`+j`) or enabled ext4 quota or project features and refuses casefolded directories because conversion would change case-insensitive lookup. Converting an fs-verity-protected ext4 or Btrfs file requires `--allow-lossy-metadata` because the destination loses the original integrity protection. Btrfs to ext4 or NTFS requires `--allow-lossy-metadata` to drop the no-copy-on-write flag (`+C`). NTFS to Btrfs preserves the same DOS attribute bits and read-only file behavior as NTFS to ext4. NTFS to Btrfs requires `--allow-lossy-metadata` because the import assigns new creation times. NTFS to Btrfs reads access and modification times directly from the NTFS timestamp fields and preserves their original precision and assigns new inode change times. Btrfs extent sharing and compression layout can change on file-copy routes. Both routes out of Btrfs require `--allow-lossy-metadata` before dropping full or simple quota configuration or an explicit inode compression policy. Compressed file contents are copied and verified as ordinary file data. Use `--user-mapping` with an NTFS source to map Windows identities to Linux ownership and modes. Btrfs to NTFS checks filename encoding, hard-link limits, and consent to lose POSIX metadata or omit symlinks and special files during both preflight and commit. It uses the same explicit loss-consent options as ext4 to NTFS. It requires `--allow-lossy-metadata` to discard preallocation or those inode flags.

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

Run the Btrfs suite with root or equivalent mount permissions and `ntfscp` from ntfs-3g. It checks four routes, metadata and sparse files, blocked conversions, contention, and write failures.

```bash
sudo python3 tests/btrfs_roundtrip.py --binaries target/release
```
