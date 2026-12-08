# fsconverter

Convert offline GPT data partitions and filesystem images on Linux between ext4, NTFS, and Btrfs in all six directions.

## Partitions

Build with Rust and Cargo. Install e2fsprogs, ntfs-3g, btrfs-progs, rsync, device-mapper, and Linux mount tools.

```sh
cargo build --release --locked
sudo target/release/partition-converter preflight /dev/sdX1 ext4 btrfs
sudo target/release/partition-converter convert /dev/sdX1 ext4 btrfs --commit
```

The partition must be offline, with enough unallocated space between the end of its filesystem and the end of the partition. If the filesystem fills the partition, shrink the filesystem first while keeping the partition boundaries. Free space inside the filesystem counts only after a shrink. The converter stores its recovery journal and snapshot data in the reserved tail and preserves the GPT partition table. Preflight checks geometry. The amount of snapshot space needed depends on the conversion. If it runs out, the converter stops before the merge. This tool is for data partitions.

NTFS imports require `--allow-lossy-metadata` for Windows ownership and ACLs. NTFS to Btrfs also assigns new creation and inode change times. The converter rejects NTFS alternate data streams, and blocks exports to NTFS that would rename files or omit symlinks.

The GPT type stays as configured. Windows automatic drive-letter assignment may require a Microsoft Basic Data partition type.

After an interruption, keep the partition offline and run status and recovery from Linux.

```sh
sudo target/release/partition-converter status /dev/sdX1
sudo target/release/partition-converter recover /dev/sdX1
```

If an abruptly stopped converter still holds the device, reboot into Linux with the partition offline and run recovery there.

## Images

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

## Code layout

- `src/bin/` contains the commands and their argument parsing.
- `src/adapters/` contains the compatibility rules for ext4, NTFS, and Btrfs.
- `src/metadata.rs` defines the source facts used by compatibility rules.
- `src/engine/` runs and verifies conversions.
- `src/filesystems/` contains low-level filesystem readers and metadata helpers.
- `src/image/` handles shared image checks, staging, and publication.
- `tests/` contains the integration, stress, and Windows check scripts.

## Desktop app

Build and launch the Linux [GPUI](https://www.gpui.rs/) app with a current stable Rust toolchain.

```sh
cargo run --locked --manifest-path gui/Cargo.toml
```

Select an offline GPT partition or open an image. Choose a target, run preflight, and review the conversion before confirming. The progress bar tracks stages. The activity panel shows tool output and error codes. Use **Recover** in the partition list to resume an interrupted merge or discard interrupted staging.

The desktop app uses the same conversion engines as the command line. Partition conversion and recovery use `pkexec` and require a desktop polkit agent. For image conversions, enable administrator permissions when the route needs to mount a filesystem. The NTFS to ext4 image route creates an output file.
