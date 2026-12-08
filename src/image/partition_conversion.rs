//! Connect native conversion engines to the partition transaction.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::adapters::Filesystem;
use crate::engine::{btrfs, ext4_to_ntfs as ntfs_engine, ntfs_to_ext4 as ext4_engine};

use super::block::Partition;
use super::partition_journal::{Journal, Recovery, Transaction};
use super::partition_preflight::{
    check_btrfs_partition, check_ext4_partition, check_ntfs_partition, is_ntfs_boot_record,
    NTFS_SECTOR,
};
use super::partition_snapshot::DeviceSnapshot;
use super::partition_transaction::{self, RecoveryOutcome};

/// Stage and verify a conversion before merging it into the selected partition.
/// This route is currently exercised by the loop-device integration suite.
pub fn ext4_to_btrfs(path: &Path) -> io::Result<()> {
    convert_partition(path, Filesystem::Ext4, Filesystem::Btrfs)
}

/// Stage and verify an ext4-to-NTFS conversion on a bounded partition snapshot.
pub fn ext4_to_ntfs(path: &Path) -> io::Result<()> {
    convert_partition(path, Filesystem::Ext4, Filesystem::Ntfs)
}

pub fn btrfs_to_ext4(path: &Path) -> io::Result<()> {
    convert_partition(path, Filesystem::Btrfs, Filesystem::Ext4)
}

pub fn btrfs_to_ntfs(path: &Path) -> io::Result<()> {
    convert_partition(path, Filesystem::Btrfs, Filesystem::Ntfs)
}

/// Import files and supported metadata with default Linux ownership and modes.
pub fn ntfs_to_ext4(path: &Path, allow_windows_metadata_loss: bool) -> io::Result<()> {
    if !allow_windows_metadata_loss {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "NTFS import requires consent to discard native Windows ownership and ACLs",
        ));
    }
    convert_partition(path, Filesystem::Ntfs, Filesystem::Ext4)
}

/// Import with default Linux ownership and modes, and new creation and inode change times.
pub fn ntfs_to_btrfs(path: &Path, allow_metadata_loss: bool) -> io::Result<()> {
    if !allow_metadata_loss {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "NTFS to Btrfs requires consent to replace Windows ownership, ACLs, creation and inode change times",
        ));
    }
    convert_partition(path, Filesystem::Ntfs, Filesystem::Btrfs)
}

fn convert_partition(path: &Path, source: Filesystem, destination: Filesystem) -> io::Result<()> {
    let partition = Partition::open(path)?;
    let inspect = |partition: &Partition| match source {
        Filesystem::Ext4 => check_ext4_partition(partition, destination),
        Filesystem::Btrfs => check_btrfs_partition(partition),
        Filesystem::Ntfs => check_ntfs_partition(partition),
    };
    let layout = inspect(&partition)?;
    let start_sector = if destination == Filesystem::Ntfs {
        partition.ntfs_start_sector()?
    } else {
        0
    };
    let mut operation_id = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut operation_id)?;
    let tx = Transaction {
        layout,
        operation_id,
        partition_id: partition.id,
        source,
        destination,
    };

    let partition = partition.into_writable()?;
    let mut backend = DeviceSnapshot::claim(
        &partition.file,
        tx,
        |view: &Path, snapshot: &Path| match (source, destination) {
            (Filesystem::Ext4, Filesystem::Btrfs) => btrfs::stage_ext4_partition(view, snapshot),
            (Filesystem::Ext4, Filesystem::Ntfs) => {
                ntfs_engine::stage_partition(view, snapshot, start_sector)
            }
            (Filesystem::Btrfs, Filesystem::Ext4) => btrfs::stage_btrfs_to_ext4(view, snapshot),
            (Filesystem::Btrfs, Filesystem::Ntfs) => {
                btrfs::stage_btrfs_to_ntfs(view, snapshot, start_sector)
            }
            (Filesystem::Ntfs, Filesystem::Ext4) => ext4_engine::stage_partition(view, snapshot),
            (Filesystem::Ntfs, Filesystem::Btrfs) => btrfs::stage_ntfs_to_btrfs(view, snapshot),
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unsupported partition route",
            )),
        },
        |path: &Path| verify_destination(&partition, tx, path),
    )?;
    // The mapper now holds the kernel claim. Recheck the bound after the
    // handoff before the transaction can write into the reserved space.
    if inspect(&partition)? != layout
        || (destination == Filesystem::Ntfs && partition.ntfs_start_sector()? != start_sector)
    {
        return Err(io::Error::other(
            "source filesystem size changed after preflight",
        ));
    }
    if source != Filesystem::Ext4 {
        backend.check_origin()?;
    }
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    partition_transaction::convert(&journal, &mut backend, tx)?;
    backend.close()
}

/// Recover an interrupted conversion when its mapper devices have been released.
pub fn recover(path: &Path) -> io::Result<RecoveryOutcome> {
    let partition = Partition::open(path)?;
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    let tx = match journal.inspect()? {
        Recovery::Staging(tx) | Recovery::ResumeMerge(tx) => tx,
        Recovery::Empty | Recovery::Complete(_) => return Ok(RecoveryOutcome::NothingPending),
    };
    if !matches!(
        (tx.source, tx.destination),
        (Filesystem::Ext4, Filesystem::Btrfs | Filesystem::Ntfs)
            | (Filesystem::Btrfs, Filesystem::Ext4 | Filesystem::Ntfs)
            | (Filesystem::Ntfs, Filesystem::Ext4 | Filesystem::Btrfs)
    ) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported partition recovery route",
        ));
    }

    let partition = partition.into_writable()?;
    let mut backend = DeviceSnapshot::claim(
        &partition.file,
        tx,
        |_: &Path, _: &Path| Err(io::Error::other("recovery cannot stage a new conversion")),
        |path: &Path| verify_destination(&partition, tx, path),
    )?;
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    // The backend also verifies the transaction before each write.
    let outcome = partition_transaction::recover(&journal, &mut backend)?;
    backend.close()?;
    Ok(outcome)
}

fn verify_destination(partition: &Partition, tx: Transaction, bounded: &Path) -> io::Result<()> {
    tx.destination.check(bounded)?;
    let raw = format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        partition.file.as_raw_fd()
    );
    let raw = Path::new(&raw);
    let trailer = partition.bytes - NTFS_SECTOR;
    if tx.destination == Filesystem::Ntfs {
        // The NTFS check on the raw device also expects a backup at its physical end.
        let volume = File::open(bounded)?;
        let mut primary = [0; NTFS_SECTOR as usize];
        volume.read_exact_at(&mut primary, 0)?;
        let mut alternate = [0; NTFS_SECTOR as usize];
        volume.read_exact_at(
            &mut alternate,
            tx.layout.snapshot_range().start - NTFS_SECTOR,
        )?;
        if primary != alternate || !is_ntfs_boot_record(&primary) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "staged NTFS boot records do not match",
            ));
        }
        partition.file.write_all_at(&primary, trailer)?;
        partition.file.sync_all()?;
        return Filesystem::Ntfs.check(raw);
    }
    if tx.source == Filesystem::Ntfs {
        // The old physical backup is outside the merge range. Clear it only
        // once the merged destination has passed its filesystem check.
        partition
            .file
            .write_all_at(&[0; NTFS_SECTOR as usize], trailer)?;
        partition.file.sync_all()?;
        if Filesystem::detect(raw)? != tx.destination {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "raw partition does not contain the expected destination",
            ));
        }
    }
    Ok(())
}
