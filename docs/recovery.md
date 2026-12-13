# Recovery and safety

[Documentation](README.md) · [Project](../README.md)

Recovery records stay on the selected partition in blocks free in both layouts. The app prepares the recovery reserve automatically. Conversion still needs enough free space for destination metadata and recovery records.

## Metadata backup status

The free-block backend now supports **all six routes**, including supported NTFS SID mappings and alternate streams. It selects physical blocks free in both layouts, stores checksummed redo records there, and publishes a locator outside the filesystem. The shared allocation layer understands ext4 and NTFS bitmaps and Btrfs physical extents, including metadata DUP mirrors.

Native route engines build and verify the destination against isolated metadata-write capture. Only changed blocks are staged temporarily; compatible file payload stays on the partition. Durable recovery depends on records stored on the partition, not on temporary host files.

Interrupted staging can be discarded. Once publication starts, recovery replays verified records forward. Recovery records are retained until the destination is checked and completion is durably recorded. A per-partition lock prevents overlapping converters. The legacy snapshot transport remains available through the lower-level API and existing CLI behavior.

Automatic preparation uses `ntfsresize`, offline `resize2fs`, or native Btrfs resize as appropriate. These native preparation steps precede the converter's redo transaction. Simulated replay interruption tests do not establish real power-cut safety during native resizing.

The import accepts the `$LXUID`, `$LXGID`, `$LXMOD`, and `$LXDEV` extended attributes that ntfs-3g and WSL store on Linux-created files. These carry Linux ownership and mode rather than Windows application metadata, so they no longer block a conversion; native Windows application EAs are still refused.

The tail journal is still written at the end of the partition. With `--free-block`, the filesystem ends before the journal, so only that small tail has to be reserved. The redo store size covers changed metadata plus any materialized or relocated payload blocks; the source and destination must therefore share at least that many free 4 KiB blocks, and the layout is bounded by the locator's run list (at most 251 runs).


## After an interruption

Keep the partition offline. Use **Recover…** in the app, or inspect and recover it with the CLI:

```sh
sudo target/release/partition-converter status /dev/sdX1
sudo target/release/partition-converter recover /dev/sdX1
```

If an abruptly terminated converter still holds Device Mapper claims, reboot into Linux with the partition offline before recovery.

`ntfsfix` performs basic NTFS checks. It does not replace full Windows `chkdsk` validation. Native resize power-cut safety and real power-cut testing remain separate from simulated transaction interruption tests.
