# Filesystem image converters

## NTFS to ext4

Build the reverse converter on Linux. It requires `ntfs-3g`, `fusermount3`, and e2fsprogs with support for `mkfs.ext4 -d` and `-E no_copy_xattrs`. The process needs permission to mount an NTFS image through FUSE. Depending on the system, this may require running the built binary with `sudo`.

```bash
cargo build --release --locked --bin ntfs-to-ext4
./target/release/ntfs-to-ext4 source.ntfs.img converted.ext4.img
```

The source must be a regular image of a single NTFS volume. Keep it offline and unchanged during conversion. The converter mounts it read-only and publishes a new ext4 image after `e2fsck -fn` succeeds. If the destination exists, the command fails. Use `--size-mib` to override the default size of the source image rounded up to MiB, plus 12.5% rounded up and 64 MiB. Compressed NTFS data may need extra room after decompression. Use `--label` to supply an ext4 label of up to 16 bytes.

The converter copies the file tree exposed by ntfs-3g, including regular files, directories, hard links, and symlinks exposed by the driver. It can preserve sparse storage. Windows ACLs, ownership, and NTFS-specific metadata do not carry over. Linux file permissions and ownership come from the mount and formatting tools. The converter rejects detected alternate data streams, special files, and names that exceed ext4's filename limit.

## ext4 to NTFS

The original converter requires 4 KiB ext4 blocks and `mkfs.ntfs`. Start with the default read-only scan. Use an unmounted backup copy for `--commit`. Commit overwrites the source, and an interruption during the boot-record writes can leave the image unusable. The forward converter skips symlinks and special files and can rename entries for Windows compatibility.

```bash
cargo run --release --locked --bin ext4-to-ntfs -- source.ext4.img
```
