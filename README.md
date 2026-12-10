# fsconverter

Convert offline Linux GPT data partitions between **ext4**, **NTFS**, and **Btrfs** using **in-place, no-copy algorithms**. All six directions reuse the original file-data blocks on supported layouts. The converter builds new filesystem metadata, verifies the staged result, and by default refuses conversions that would require moving file data. Optional mixed mode selectively rewrites supported incompatible representations.

> [!IMPORTANT]
> Two recovery backends are available. The default reserves space between the filesystem and the end of the partition for the changed metadata blocks, the snapshot index, and a 16 KiB recovery journal. For NTFS → ext4 on a nearly full partition, `--free-block` stores checksummed metadata redo records in blocks that are free in both layouts, so the tail only needs room for the journal and a one-block locator (about 28 KiB minimum; 1 MiB recommended).

## No-copy conversion status

| Route | Implementation |
| --- | --- |
| ext4 → NTFS | Builds NTFS metadata referencing the original file extents |
| ext4 → Btrfs | Uses native conversion with file inlining disabled and verifies disk locations |
| NTFS → ext4 | Builds ext4 metadata referencing the original NTFS file extents |
| NTFS → Btrfs | Binds the original extents into ext4 metadata, then converts that metadata to Btrfs |
| Btrfs → ext4 | Resolves Btrfs logical extents to physical blocks and binds them into ext4 metadata |
| Btrfs → NTFS | Binds the original extents into ext4 metadata, then generates NTFS metadata |

The former file-copy conversion pipelines and unsafe shrink workflow have been removed. Verification reads file contents and checksums. Metadata construction still writes directory entries, allocation maps, attributes, and recovery records.

## Optional mixed mode

The GUI's **Allow rewriting incompatible data** toggle is off by default. The CLI equivalent is `--allow-data-rewrite`.

Currently, mixed mode supports small NTFS files stored inside MFT records, including hardlinks, when converting to ext4 or Btrfs. Each unique resident file is written to a free source cluster through the staged snapshot and checked byte for byte, including when full content verification is disabled. Ordinary nonresident file extents retain their original disk locations. The activity log reports rewritten bytes, files, and allocated clusters. Extra free clusters and recovery storage are required.

Alternate streams, encoded/compressed data, shared Btrfs extents and other unsupported layouts still stop conversion. This toggle does not enable a whole-filesystem file-copy fallback. Preflight checks partition eligibility, while staging determines whether the file layouts can be converted.

## Metadata backup status

The free-block backend is available for **NTFS → ext4** via `--free-block`. It selects blocks free in both layouts, writes checksummed redo records for the staged ext4 metadata, and publishes a locator in the reserved tail. Publication replays every record only after validating the whole index, then verifies the destination and retires the locator. Interrupted staging is discarded, and interrupted publication is replayed forward.

The default partition-tail snapshot remains available for every route and is still required when either filesystem leaves no common free space. With `--free-block`, `--allow-data-rewrite` materializes MFT-resident files through the same redo records; alternate NTFS data streams are not yet supported.

The import accepts the `$LXUID`, `$LXGID`, `$LXMOD`, and `$LXDEV` extended attributes that ntfs-3g and WSL store on Linux-created files. These carry Linux ownership and mode rather than Windows application metadata, so they no longer block a conversion; native Windows application EAs are still refused.

The tail journal is still written at the end of the partition. With `--free-block`, the filesystem ends before the journal, so only that small tail has to be reserved. The redo store size equals the changed metadata size; the source and destination must therefore share at least that many free 4 KiB blocks, and the layout is bounded by the locator's run list (at most 251 runs).

## Prerequisites

- **Rust toolchain**: Rust `1.89` or newer with Cargo
- **System tools**: `e2fsprogs` (including `filefrag`, `debugfs`, and `tune2fs`), `ntfs-3g`, `btrfs-progs`, `rsync`, `device-mapper` (`dmsetup`), and Linux block/mount utilities (`lsblk`, `blkid`, `blockdev`)
- **Desktop app elevation**: `pkexec` and a running desktop polkit authentication agent

Build the CLI binary:

```sh
cargo build --release --locked
```

Launch the [GPUI](https://www.gpui.rs/) desktop app:

```sh
cargo run --locked --manifest-path gui/Cargo.toml
```

You can also preselect an offline GPT partition on startup:

```sh
cargo run --locked --manifest-path gui/Cargo.toml -- --partition /dev/sdX1
```

## Desktop UI

The desktop app shares the same conversion and recovery engines as `partition-converter`, elevating privileged `--worker` operations through `pkexec` while streaming stage progress (`FSCONVERTER_STAGE`) and diagnostics (`FSCONVERTER_ERROR`) to the activity panel.

| Partition Discovery & Selection | Selected Partition & Target Options |
| :---: | :---: |
| ![fsconverter desktop UI showing GPT partition discovery](docs/gui-overview.png) | ![fsconverter desktop UI with an offline ext4 partition selected](docs/gui-selected.png) |

1. **Select a source**: Pick an offline GPT partition from the **Source** list (mounted partitions cannot be selected; click **Refresh** to rescan via `lsblk`).
2. **Choose a target**: Select a different filesystem from the source. For an NTFS source, review the permission mapping and metadata options.
3. **Preflight & confirm**: Click **Run preflight** to check geometry and reserved tail space without modifying the source. Review the **Activity** log, then click **Review conversion** → **Confirm conversion**. The conversion itself checks the final layout and available snapshot space before merging.
4. **Monitor stages**: The progress bar tracks `Checking source` → `Preparing partition snapshot` → `Converting filesystem` → `Verifying output` → `Merging into partition`.
5. **Recover**: Click **Recover…** on any offline partition to resume an interrupted merge or discard interrupted staging.

## CLI Usage

Run privileged partition commands with `sudo target/release/partition-converter`:

```sh
# 1. Inspect an existing recovery journal in the reserved partition tail
sudo target/release/partition-converter status /dev/sdX1

# 2. Validate geometry, alignment, and snapshot bounds without writing
sudo target/release/partition-converter preflight /dev/sdX1 ext4 ntfs

# 3. Stage, verify, and merge the conversion in place
sudo target/release/partition-converter convert /dev/sdX1 ext4 ntfs --commit

# 4. Resume an interrupted merge or discard incomplete staging
sudo target/release/partition-converter recover /dev/sdX1
```

For NTFS → ext4 on a partition with almost no tail space, use the free-block backend for both preflight and conversion:

```sh
sudo target/release/partition-converter preflight /dev/sdX1 ntfs ext4 --allow-lossy-metadata --allow-data-rewrite --free-block
sudo target/release/partition-converter convert /dev/sdX1 ntfs ext4 --commit --allow-lossy-metadata --allow-data-rewrite --free-block
```

`--allow-data-rewrite` is needed when the volume contains MFT-resident files, which a nearly full games volume usually does.

`--free-block` requires the NTFS volume to end before the partition end, leaving room for the 16 KiB journal and the locator (about 28 KiB minimum, 1 MiB recommended). Shrink the NTFS volume by that amount first, for example with `ntfsresize --size`. A clean shutdown after resizing clears the volume's scheduled-check flag.

For NTFS → ext4 with an explicit NTFS-3G SID map, use the same flags for preflight and conversion:

```sh
sudo target/release/partition-converter preflight /dev/sdX1 ntfs ext4 --allow-lossy-metadata --ntfs-user-map ./UserMapping
sudo target/release/partition-converter convert /dev/sdX1 ntfs ext4 --commit --allow-lossy-metadata --ntfs-user-map ./UserMapping
```

### Data-loss disclaimer

I take no responsibility for data loss, corruption, or recovery costs.

### Conversion Routes & Metadata Rules

- NTFS destinations refuse layouts that would move file data or rename entries, and refuse symlinks and special files. `--allow-lossy-metadata` permits replacing Linux ownership and permissions.
- NTFS imports require `--allow-lossy-metadata`. An explicit `--ntfs-user-map` can project supported Windows permissions into Linux ACLs while preserving the original security descriptors. Resident file data requires optional mixed mode. Alternate streams are still refused.
- Btrfs destinations disable small-file inlining and refuse files in Btrfs's reserved disk areas. Btrfs exports refuse encoded, inline, or shared extents that the destination cannot reference directly.

Before any route authorizes a merge, fsconverter audits the persisted snapshot for writes to file-data blocks. Required recovery space varies with the volume and its metadata. The activity log reports the verified size of the staged changes before merge.

> [!NOTE]
> The GPT partition type GUID is preserved as configured. Windows automatic drive-letter assignment may require a Microsoft Basic Data partition type.

> [!WARNING]
> After an interrupted conversion, keep the partition offline and run `status` and `recover` from Linux. If an abruptly terminated converter still holds Device Mapper claims, reboot into Linux with the partition offline before running recovery.

## Architecture

### System & Transaction Flow

```mermaid
flowchart TB
    subgraph UI["User Interfaces"]
        GUI["fsconverter-gui (GPUI) - gui/src/view, partitions.rs"]
        CLI["partition-converter CLI - src/bin/partition-converter.rs"]
    end

    subgraph Privilege["Privileged Execution"]
        Worker["gui/src/job.rs - pkexec --worker (check, convert, recover)"]
    end

    subgraph Core["Core Library (src/lib.rs)"]
        Adapters["adapters/ and metadata.rs - ext4, ntfs, btrfs rules"]
        Preflight["image/block.rs and partition_preflight.rs - O_EXCL, PARTUUID, bounds"]
        Tx["image/partition_transaction.rs - Begin, Stage, Record Merge, Merge, Verify, Complete"]
        Snapshot["image/partition_snapshot.rs - DM origin, store, snapshot, snapshot-merge"]
        Audit["image/snapshot_changes.rs - audit staged writes against file extents"]
        Journal["image/partition_journal.rs - 16 KiB tail journal (FSCJNL02)"]
        Engines["engine/ and filesystems/ - btrfs, ext4_to_ntfs, ntfs_to_ext4, progress"]
    end

    GUI -->|"lsblk --json + pkexec"| Worker
    Worker --> Preflight
    Worker --> Tx
    CLI --> Preflight
    CLI --> Tx

    Preflight --> Adapters
    Tx --> Journal
    Tx --> Snapshot
    Snapshot -->|"stage(source-view, snapshot)"| Engines
    Snapshot -->|"before merge"| Audit
    Snapshot -->|"verify(origin)"| Adapters
    Engines --> Adapters
```

### On-Partition Tail Layout

The converter leaves the GPT table intact and divides the partition into three contiguous 4 KiB-aligned regions during conversion:

```text
+----------------------------------+----------------------+-------------------------+
| Source / Destination Filesystem  | Snapshot Store       | Tail Journal (16 KiB)   |
| 0 .. filesystem_bytes            | filesystem_bytes ..  | 4 x 4 KiB slots         |
| (DM origin mapping)              | Metadata changes     | STAGING/MERGING/COMPLETE|
+----------------------------------+----------------------+-------------------------+
```

With `--free-block`, the middle region is not used: the changed metadata is stored as redo records in blocks free in both layouts, and one locator block sits immediately before the journal:

```text
+----------------------------------+---------+-------------------------+
| Source / Destination Filesystem  | Locator | Tail Journal (16 KiB)   |
| 0 .. filesystem_bytes            | 1 block | 4 x 4 KiB slots         |
+----------------------------------+---------+-------------------------+
```

- **Staging (`FSCJNL02` `STAGING`)**: Copy-on-write writes go exclusively to the snapshot store while the read-only source view remains untouched. If interrupted here, `recover` discards staging and the source filesystem stays intact.
- **Publication (`FSCJNL02` `MERGING` → `COMPLETE`)**: Once the staged destination passes verification, the merge intent is flushed to the journal and `dm-snapshot-merge` commits blocks back into the origin range. If interrupted during merge, `recover` resumes forward until verification passes.

### Code Layout

- `src/bin/`: CLI entry point (`partition-converter`) and command/flag parsing.
- `src/adapters/` & `src/metadata.rs`: Filesystem detection, label/timestamp/filename policies, and compatibility checks for ext4, NTFS, and Btrfs.
- `src/engine/`: Conversion and verification pipelines (`btrfs`, `ext4_to_ntfs`, `ntfs_to_ext4`, and `progress` reporting).
- `src/filesystems/`: Low-level filesystem readers, DOS attributes/timestamps, mount wrappers, and metadata helpers.
- `src/image/`: Exclusive block device locking (`block.rs`), read-only preflight (`partition_preflight.rs`), Device Mapper snapshot transport (`partition_snapshot.rs`), free-block redo backend (`free_block_backend.rs`), metadata redo log and store selection (`metadata_replay.rs`, `metadata_store.rs`), tail journal (`partition_journal.rs`), and transaction state machine (`partition_transaction.rs`).
- `gui/src/`: GPUI desktop frontend, `lsblk` partition discovery, and `pkexec` worker IPC.
- `tests/`: Integration, fault-injection, snapshot, stress, and Windows verification scripts.
