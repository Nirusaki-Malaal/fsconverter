//! Read-only checks for native conversion of an ext4 partition.

use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::adapters::Filesystem;
use crate::filesystems::ext4::{
    EXT4_FEATURE_INCOMPAT_EA_INODE, EXT4_FEATURE_INCOMPAT_INLINE_DATA,
    EXT4_FEATURE_RO_COMPAT_BIGALLOC,
};

use super::block::{require_snapshot_alignment, Partition};
use super::checks::{ext4_quota_features, read_ext4_layout};
use super::io::capture;
use super::partition_journal::{Journal, Layout, Recovery, CHUNK, JOURNAL_BYTES};

const MIN_NATIVE_SIZE: u64 = 112 * 1024 * 1024;

/// Resolve geometry before any writable mapping is set up. A successful check
/// still requires staging and verification before the source can be modified.
pub fn ext4_to_btrfs(path: &Path) -> io::Result<Layout> {
    check_ext4_partition(&Partition::open(path)?, Filesystem::Btrfs)
}

pub(super) fn check_ext4_partition(
    partition: &Partition,
    destination: Filesystem,
) -> io::Result<Layout> {
    require_snapshot_alignment(&partition.file, CHUNK)?;
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    if journal.inspect()? != Recovery::Empty {
        return Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "partition has a conversion journal; run partition-converter status first",
        ));
    }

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
            if u32::try_from(partition.ntfs_start_sector()?).is_err() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "partition start does not fit the NTFS boot record",
                ));
            }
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
