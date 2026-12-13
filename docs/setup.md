# Setup and development

[Documentation](README.md) · [Project](../README.md)

## Requirements

- Linux, GNU Make, and Rust 1.89 or newer with Cargo.
- Filesystem tools: `e2fsprogs` (including `filefrag`, `debugfs`, and `tune2fs`), `ntfs-3g`, `btrfs-progs`, and `rsync`.
- Partition tools: `device-mapper` (`dmsetup`), `psmisc` (`fuser`), `udev` (`udevadm`), and Linux block/mount utilities (`lsblk`, `blkid`, `blockdev`, `mount`, and `umount`).
- Desktop elevation: `pkexec` and a running polkit authentication agent.
- The platform libraries needed to build GPUI on your Linux distribution.

Run the app as your normal desktop user. It requests administrator access for privileged operations.

## Make commands

Run these from the repository root:

| Command | Action |
| --- | --- |
| `make` or `make build` | Build the release CLI and GUI |
| `make run` | Build and launch the release GUI |
| `make cli` | Build only the release CLI |
| `make gui` | Build only the release GUI |
| `make check` | Check both projects and their test targets |
| `make test` | Run ordinary Rust tests for both projects (privileged tests stay opt-in) |
| `make clean` | Remove Cargo build artifacts for both projects |
| `make help` | Show the command list |

Both projects use their committed Cargo lockfiles. Override the Cargo executable with `make CARGO=/path/to/cargo` if needed.

The release binaries are `target/release/partition-converter` and `gui/target/release/fsconverter-gui`.

To preselect a partition:

```sh
make gui
./gui/target/release/fsconverter-gui --partition /dev/sdX1
```

## Advanced validation

`make test` does not run the Python scripts that mount or convert block devices. Those scripts under `tests/` are separate, privileged integration and stress tests; review their fixture requirements before running them. The privileged Rust partition tests are marked `#[ignore]` and are also skipped by default.

The physical-route driver requires an explicitly labelled disposable 5 GiB partition and a recorded test manifest. It converts that partition. Never point it at a partition containing your only copy of important data.

See [conversion details](conversion.md) for supported representations and [recovery](recovery.md) for transaction and native-resize limitations.
