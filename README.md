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

## Code layout

- `src/bin/` contains the three commands and their argument parsing.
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

Browse for or drop an offline image containing a single filesystem. Choose a target, run preflight, and review the conversion before confirming. The progress bar tracks stages. The activity panel shows tool output and error codes.

The desktop app uses the same conversion engines as the command line. Five routes replace the selected image after verification. NTFS → ext4 creates a new image. Physical block devices and mounted images are unsupported. Use the administrator option if your route requires mount permissions. That option uses `pkexec` and a working desktop polkit agent. Native file dialogs use the desktop portal.
