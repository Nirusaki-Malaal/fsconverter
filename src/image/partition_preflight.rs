//! Read-only checks for native conversion of an ext4 partition.

use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::adapters::{Filesystem, Route};
use crate::filesystems::ext4::{
    EXT4_FEATURE_INCOMPAT_EA_INODE, EXT4_FEATURE_INCOMPAT_INLINE_DATA,
    EXT4_FEATURE_RO_COMPAT_BIGALLOC,
};

use super::block::{require_snapshot_alignment, Partition};
use super::checks::{
    ext4_quota_features, is_ntfs_boot_record, ntfs_volume_bytes, read_ext4_layout, NTFS_SECTOR,
};
use super::io::capture;
use super::partition_journal::{Journal, Layout, Recovery, CHUNK, JOURNAL_BYTES};

const MIN_NATIVE_SIZE: u64 = 112 * 1024 * 1024;

/// Resolve geometry before any writable mapping is set up. A successful check
/// still requires staging and verification before the source can be modified.
pub fn ext4_to_btrfs(path: &Path) -> io::Result<Layout> {
    inspect(path, Filesystem::Ext4, Filesystem::Btrfs, None)
}

pub fn inspect(
    path: &Path,
    source: Filesystem,
    destination: Filesystem,
    expected_uuid: Option<&str>,
) -> io::Result<Layout> {
    inspect_with_consent(path, source, destination, expected_uuid, false)
}

pub fn inspect_with_consent(
    path: &Path,
    source: Filesystem,
    destination: Filesystem,
    expected_uuid: Option<&str>,
    allow_permissions_loss: bool,
) -> io::Result<Layout> {
    let route = Route::between(source, destination)?;
    let partition = Partition::open(path)?;
    partition.verify_uuid(expected_uuid)?;
    let layout = check_partition(&partition, source, destination)?;
    if source == Filesystem::Ext4 {
        protected_ext4_payload(&partition.file, layout, route, allow_permissions_loss)?;
    }
    Ok(layout)
}

pub(super) fn protected_ext4_payload(
    file: &std::fs::File,
    layout: Layout,
    route: Route,
    allow_permissions_loss: bool,
) -> io::Result<super::bitmap::BitSet> {
    let reader = crate::adapters::ext4::open(file, layout.snapshot_range().start)?;
    let scan = reader.scan()?;
    match route {
        Route::Ext4ToNtfs => {
            crate::engine::ext4_to_ntfs::check_export_metadata(&scan, allow_permissions_loss)?;
        }
        Route::Ext4ToBtrfs => crate::engine::btrfs::check_payload_locations(&scan.data_map)?,
        _ => unreachable!("no-copy route was checked before opening the partition"),
    }
    Ok(scan.data_map)
}

pub(super) fn check_partition(
    partition: &Partition,
    source: Filesystem,
    destination: Filesystem,
) -> io::Result<Layout> {
    check_available(partition, source)?;
    if destination == Filesystem::Ntfs && u32::try_from(partition.ntfs_start_sector()?).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "partition start does not fit the NTFS boot record",
        ));
    }
    match source {
        Filesystem::Ext4 => check_ext4_partition(partition, destination),
        Filesystem::Btrfs => check_btrfs_partition(partition),
        Filesystem::Ntfs => check_ntfs_partition(partition),
    }
}

fn check_ext4_partition(partition: &Partition, destination: Filesystem) -> io::Result<Layout> {
    let source = read_ext4_layout(&partition.file)?;
    if source.filesystem_bytes > partition.bytes
        || partition.bytes - source.filesystem_bytes < JOURNAL_BYTES + 3 * CHUNK
    {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "ext4 leaves no usable snapshot and journal space in the partition tail",
        ));
    }
    match destination {
        Filesystem::Btrfs => {
            if source.block_size != CHUNK
                || source.incompat
                    & (EXT4_FEATURE_INCOMPAT_INLINE_DATA | EXT4_FEATURE_INCOMPAT_EA_INODE)
                    != 0
                || source.ro_compat & EXT4_FEATURE_RO_COMPAT_BIGALLOC != 0
                || ext4_quota_features(source.ro_compat).is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "this ext4 layout requires feature handling beyond native partition conversion",
                ));
            }
            if source.filesystem_bytes < MIN_NATIVE_SIZE {
                return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "native ext4-to-Btrfs partition preflight requires at least 112 MiB of filesystem space",
        ));
            }
        }
        Filesystem::Ntfs => {
            if source.block_size != CHUNK {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "native ext4-to-NTFS requires 4096-byte ext4 blocks",
                ));
            }
        }
        Filesystem::Ext4 => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a different destination filesystem",
            ))
        }
    }

    let layout = Layout::new(partition.bytes, source.filesystem_bytes)?;
    // The child opens the pinned device via its inherited stdin, so aliases
    // or a replacement path cannot redirect the check to a different disk.
    let probe = || partition.file.try_clone().map(Stdio::from);
    let detected = capture(
        Command::new("blkid")
            .args(["-p", "-s", "TYPE", "-o", "value", "/proc/self/fd/0"])
            .stdin(probe()?),
    )?;
    if !matches!(detected.stdout.as_slice(), b"ext4\n") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the selected partition does not contain an unambiguous ext4 filesystem",
        ));
    }
    capture(
        Command::new("e2fsck")
            .args(["-f", "-n", "/proc/self/fd/0"])
            .stdin(probe()?),
    )?;
    Ok(layout)
}

/// Check the Btrfs geometry and reject a pending log before reserving snapshot space.
pub fn btrfs_to_ext4(path: &Path) -> io::Result<Layout> {
    inspect(path, Filesystem::Btrfs, Filesystem::Ext4, None)
}

fn check_btrfs_partition(partition: &Partition) -> io::Result<Layout> {
    use std::os::fd::AsRawFd;

    let pinned = format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        partition.file.as_raw_fd()
    );
    let device = Path::new(&pinned);
    if Filesystem::detect(device)? != Filesystem::Btrfs {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a Btrfs partition",
        ));
    }
    let result = capture(
        Command::new("btrfs")
            .args(["inspect-internal", "dump-super"])
            .arg(device),
    )?;
    let report = std::str::from_utf8(&result.stdout).map_err(io::Error::other)?;
    let field = |key: &str| -> io::Result<u64> {
        let mut matches = report.lines().filter_map(|line| {
            let mut columns = line.split_whitespace();
            if columns.next()? != key {
                return None;
            }
            columns.next()?.parse::<u64>().ok()
        });
        match (matches.next(), matches.next()) {
            (Some(value), None) if value > 0 => Ok(value),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid Btrfs geometry field {key}"),
            )),
        }
    };
    if field("num_devices")? != 1
        || !report.lines().any(|line| {
            let mut columns = line.split_whitespace();
            columns.next() == Some("log_root") && columns.next() == Some("0")
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "expected a single Btrfs device with no pending tree log",
        ));
    }
    let bytes = field("dev_item.total_bytes")?;
    if bytes != field("total_bytes")? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Btrfs device and filesystem sizes differ",
        ));
    }
    if bytes > partition.bytes || partition.bytes - bytes < JOURNAL_BYTES + 3 * CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "Btrfs leaves no usable snapshot and journal space in the partition tail",
        ));
    }
    Layout::new(partition.bytes, bytes)
}

fn check_ntfs_partition(partition: &Partition) -> io::Result<Layout> {
    let bounded = ntfs_checked_bytes(partition, true)?
        .checked_next_multiple_of(CHUNK)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid aligned NTFS volume size",
            )
        })?;
    if partition.bytes.saturating_sub(bounded) < JOURNAL_BYTES + 3 * CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "NTFS leaves no usable snapshot and journal space in the partition tail",
        ));
    }
    Layout::new(partition.bytes, bounded)
}

/// Free-block staging only needs the journal (four blocks) plus one locator
/// block, so a much smaller tail suffices. The tail still has to be outside
/// the filesystem and aligned.
fn check_ntfs_free_block(partition: &Partition) -> io::Result<Layout> {
    let bounded = ntfs_checked_bytes(partition, false)?
        .checked_next_multiple_of(CHUNK)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid aligned NTFS volume size",
            )
        })?;
    if partition.bytes.saturating_sub(bounded) < JOURNAL_BYTES + 2 * CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "NTFS leaves no usable journal and locator space in the partition tail",
        ));
    }
    Layout::new(partition.bytes, bounded)
}

/// Preflight for the free-block backend. Only NTFS to ext4 is supported, and
/// the stale copy of the old boot sector in the released tail is expected, so
/// the partition-end conflict check is deliberately skipped.
pub fn check_free_block(
    path: &Path,
    source: Filesystem,
    destination: Filesystem,
    expected_uuid: Option<&str>,
) -> io::Result<Layout> {
    let partition = Partition::open(path)?;
    partition.verify_uuid(expected_uuid)?;
    check_free_block_partition(&partition, source, destination)
}

pub(super) fn check_free_block_partition(
    partition: &Partition,
    source: Filesystem,
    destination: Filesystem,
) -> io::Result<Layout> {
    if Route::between(source, destination)? != Route::NtfsToExt4 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "--free-block currently supports only NTFS to ext4",
        ));
    }
    check_available(partition, source)?;
    check_ntfs_free_block(partition)
}

pub(super) fn ntfs_checked_bytes(
    partition: &Partition,
    require_free_tail: bool,
) -> io::Result<u64> {
    partition.ntfs_start_sector()?;
    let mut primary = [0; NTFS_SECTOR as usize];
    partition.file.read_exact_at(&mut primary, 0)?;
    let bytes = ntfs_volume_bytes(&primary)?;
    if !(NTFS_SECTOR..=partition.bytes).contains(&bytes) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "NTFS volume extends outside the partition",
        ));
    }
    let mut backup = [0; NTFS_SECTOR as usize];
    partition
        .file
        .read_exact_at(&mut backup, bytes - NTFS_SECTOR)?;
    let mut valid_inner = backup == primary;
    // `ntfsresize` can record a sector count that stops one cluster before the
    // real end; the alternate boot sector then sits at the rounded-up end.
    if !valid_inner && bytes % CHUNK != 0 {
        let rounded = bytes.next_multiple_of(CHUNK);
        if rounded <= partition.bytes {
            partition
                .file
                .read_exact_at(&mut backup, rounded - NTFS_SECTOR)?;
            valid_inner = backup == primary;
        }
    }
    if require_free_tail {
        // The reserved tail must not still hold a live alternate boot sector.
        partition
            .file
            .read_exact_at(&mut backup, partition.bytes - NTFS_SECTOR)?;
        if is_ntfs_boot_record(&backup) && backup != primary {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "conflicting NTFS boot record at the end of the partition",
            ));
        }
        if !valid_inner && backup != primary {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "NTFS boot records do not have a matching alternate copy",
            ));
        }
    } else if !valid_inner {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "NTFS boot records do not have a matching alternate copy",
        ));
    }
    Ok(bytes)
}

pub(super) fn check_available(partition: &Partition, source: Filesystem) -> io::Result<()> {
    require_snapshot_alignment(&partition.file, CHUNK)?;
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    match journal.inspect()? {
        Recovery::Empty => Ok(()),
        Recovery::Complete(tx) if tx.destination == source => Ok(()),
        Recovery::Complete(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "selected source differs from the last completed partition conversion",
        )),
        Recovery::Staging(_) | Recovery::ResumeMerge(_) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "partition has an interrupted conversion. Run partition-converter status first",
        )),
    }
}
