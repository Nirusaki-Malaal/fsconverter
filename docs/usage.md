# GUI and CLI usage

[Documentation](README.md) · [Project](../README.md)

## Desktop UI

The screenshots below show an earlier UI. The current app uses a black theme.

The desktop app shares the same conversion and recovery engines as `partition-converter`, elevating privileged `--worker` operations through `pkexec` while streaming stage progress (`FSCONVERTER_STAGE`) and diagnostics (`FSCONVERTER_ERROR`) to the activity panel.

| Partition Discovery & Selection | Selected Partition & Target Options |
| :---: | :---: |
| ![fsconverter desktop UI showing GPT partition discovery](gui-overview.png) | ![fsconverter desktop UI with an offline ext4 partition selected](gui-selected.png) |

1. **Select a partition** and a different **target filesystem**.
2. Click **Convert partition** and confirm. The app obtains administrator access and handles preparation automatically. System volumes and busy filesystems are blocked.
3. Follow the progress bar and expandable **verbose details**. Logs include native checks, allocation counts, recovery-record storage, and publication progress. **Copy log** copies the displayed history.

Optional **Advanced options** contain SID mapping, selective rewriting, content verification, read-only preflight, and an optional maximum-speed mode for Btrfs destinations. Maximum-speed mode skips content verification and creates files without data checksums; metadata checksums and recovery remain enabled. Recovery-space controls are not exposed. The **Recover…** action discards interrupted staging or resumes interrupted publication.

The privileged worker runs through `pkexec`. Unmounting flushes the selected filesystem first, tries normal unmount, and permits a force fallback only after checking filesystem users. It never uses lazy detach or kills applications to obtain access. NTFS preparation uses `ntfsfix` for basic NTFS checks; full Windows `chkdsk` validation remains separate.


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

The GUI automatically prepares and uses free-block recovery for every route. To use the same recovery transport explicitly from the CLI on an already prepared partition:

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
- NTFS imports require `--allow-lossy-metadata`. An explicit `--ntfs-user-map` can project supported Windows permissions into Linux ACLs while preserving the original security descriptors. Resident file data and reversible alternate-stream translation require mixed mode, which is enabled automatically in the GUI.
- Btrfs destinations disable small-file inlining and refuse files in Btrfs's reserved disk areas. Btrfs exports refuse encoded, inline, or shared extents that the destination cannot reference directly.

Before any route authorizes publication, fsconverter audits staged writes against protected file-data blocks and validates recovery records. Required recovery space varies with the volume and its metadata. The activity log reports the verified size of the staged changes before merge.

> [!NOTE]
> The GPT partition type GUID is preserved as configured. Windows automatic drive-letter assignment may require a Microsoft Basic Data partition type.

> [!WARNING]
> After an interrupted conversion, keep the partition offline and run `status` and `recover` from Linux. If an abruptly terminated converter still holds Device Mapper claims, reboot into Linux with the partition offline before running recovery.
