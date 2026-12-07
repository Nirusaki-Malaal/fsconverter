# fsconverter

Convert offline filesystem images on Linux between ext4, NTFS, and Btrfs in all six directions. The converter uses in-place algorithms on staged images where supported and rebuilds the filesystem for other routes. It checks the staged result before replacing the original image. The standalone NTFS-to-ext4 command writes a separate image.

Build with Rust and Cargo. Install e2fsprogs, ntfs-3g, btrfs-progs, rsync, and Linux mount tools for the routes you use.

```sh
cargo build --release --locked

# ext4 → NTFS
sudo target/release/ext4-to-ntfs disk.img --commit --verify-data

# NTFS → ext4
sudo target/release/ntfs-to-ext4 disk.img new-ext4.img --verify-data

# ext4 or NTFS → Btrfs
sudo target/release/btrfs-converter disk.img --to btrfs --commit

# Btrfs → ext4 or NTFS
sudo target/release/btrfs-converter disk.img --to ext4 --commit
sudo target/release/btrfs-converter disk.img --to ntfs --commit
```

Use a backed-up, unmounted image with enough free space for staging. Omit `--commit` where shown to preview the conversion. Check `--help` for options and review any metadata loss before committing.
