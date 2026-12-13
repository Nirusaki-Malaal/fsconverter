# Architecture

[Documentation](README.md) · [Project](../README.md)

## Shared conversion flow

The GUI and CLI use the same filesystem adapters and conversion engines. The GUI handles administrator access, unmounting, and native recovery-reserve preparation before starting the conversion transaction.

```mermaid
flowchart TD
    GUI[GPUI desktop app] --> Worker[Privileged worker]
    CLI[Partition CLI] --> Preflight[Partition identity, locks and preflight]
    Worker --> Prepare[Unmount and prepare recovery reserve]
    Prepare --> Preflight
    Preflight --> Adapters[ext4 / NTFS / Btrfs adapters]
    Adapters --> Stage[Build destination metadata and verify payload bindings]
    Stage --> Capture[Capture changed metadata blocks]
    Capture --> Store[Flush redo records in common free blocks]
    Store --> Intent[Record durable publication intent]
    Intent --> Replay[Replay metadata into the partition]
    Replay --> Verify[Verify the destination]
    Verify --> Complete[Record durable completion]
    Complete --> Retire[Retire the recovery locator]
```

Compatible file payload remains at its existing disk locations. Supported resident files and alternate streams can use selective rewriting. The metadata-write capture uses temporary host storage during staging; recovery after publication relies on durable on-partition redo records.

The lower-level snapshot transport remains available. Its transaction writes and merges an on-partition Device Mapper snapshot instead of using common-free-block redo records.

## On-partition layouts

The GPT table stays intact. The lower-level snapshot transport divides the partition into three contiguous 4 KiB-aligned regions:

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

For this snapshot transport:

- **Staging (`FSCJNL02` `STAGING`)**: Copy-on-write writes go exclusively to the snapshot store while the read-only source view remains untouched. If interrupted here, `recover` discards staging and the source filesystem stays intact.
- **Publication (`FSCJNL02` `MERGING` → `COMPLETE`)**: Once the staged destination passes verification, the merge intent is flushed to the journal and `dm-snapshot-merge` commits blocks back into the origin range. If interrupted during merge, `recover` resumes forward until verification passes.

## Code layout

- `src/bin/`: CLI entry point (`partition-converter`) and command/flag parsing.
- `src/adapters/` & `src/metadata.rs`: Filesystem detection, label/timestamp/filename policies, and compatibility checks for ext4, NTFS, and Btrfs.
- `src/engine/`: Conversion and verification pipelines (`btrfs`, `ext4_to_ntfs`, `ntfs_to_ext4`, and `progress` reporting).
- `src/filesystems/`: Low-level filesystem readers, DOS attributes/timestamps, mount wrappers, and metadata helpers.
- `src/image/`: Exclusive block device locking (`block.rs`), read-only preflight (`partition_preflight.rs`), Device Mapper snapshot transport (`partition_snapshot.rs`), metadata-write capture (`metadata_capture.rs`), physical allocation maps (`allocation.rs`), automatic preparation (`partition_prepare.rs`), free-block redo backend (`free_block_backend.rs`), metadata redo log and store selection (`metadata_replay.rs`, `metadata_store.rs`), tail journal (`partition_journal.rs`), and transaction state machine (`partition_transaction.rs`).
- `gui/src/`: GPUI desktop frontend, `lsblk` partition discovery, and `pkexec` worker IPC.
- `tests/`: Integration, fault-injection, snapshot, stress, and Windows verification scripts.
