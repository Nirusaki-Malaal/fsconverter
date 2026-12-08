//! Connect native conversion engines to the partition transaction.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::adapters::{Filesystem, Route};
use crate::engine::progress::{report, Stage};
use crate::engine::{btrfs, ext4_to_ntfs as ntfs_engine, ntfs_to_ext4 as ext4_engine};

use super::block::Partition;
use super::checks::{is_ntfs_boot_record, NTFS_SECTOR};
use super::partition_journal::{Journal, Recovery, Transaction};
use super::partition_preflight::check_partition;
use super::partition_snapshot::DeviceSnapshot;
use super::partition_transaction::{self, RecoveryOutcome};

/// Stage and verify a conversion before merging it into the selected partition.
/// This route is currently exercised by the loop-device integration suite.
pub fn ext4_to_btrfs(path: &Path) -> io::Result<()> {
    convert(path, Filesystem::Ext4, Filesystem::Btrfs, false, None)
}

/// Stage and verify an ext4-to-NTFS conversion on a bounded partition snapshot.
pub fn ext4_to_ntfs(path: &Path) -> io::Result<()> {
    convert(path, Filesystem::Ext4, Filesystem::Ntfs, false, None)
}

pub fn btrfs_to_ext4(path: &Path) -> io::Result<()> {
    convert(path, Filesystem::Btrfs, Filesystem::Ext4, false, None)
}

pub fn btrfs_to_ntfs(path: &Path) -> io::Result<()> {
    convert(path, Filesystem::Btrfs, Filesystem::Ntfs, false, None)
}

/// Import files and supported metadata with default Linux ownership and modes.
pub fn ntfs_to_ext4(path: &Path, allow_windows_metadata_loss: bool) -> io::Result<()> {
    convert(
        path,
        Filesystem::Ntfs,
        Filesystem::Ext4,
        allow_windows_metadata_loss,
        None,
    )
}

/// Import with default Linux ownership and modes, and new creation and inode change times.
pub fn ntfs_to_btrfs(path: &Path, allow_metadata_loss: bool) -> io::Result<()> {
    convert(
        path,
        Filesystem::Ntfs,
        Filesystem::Btrfs,
        allow_metadata_loss,
        None,
    )
}

pub fn convert(
    path: &Path,
    source: Filesystem,
    destination: Filesystem,
    allow_metadata_loss: bool,
    expected_uuid: Option<&str>,
) -> io::Result<()> {
    let route = Route::between(source, destination)?;
    validate_consent(route, allow_metadata_loss)?;
    report(Stage::Check);
    let partition = Partition::open(path)?;
    partition.verify_uuid(expected_uuid)?;
    let inspect = |partition: &Partition| check_partition(partition, source, destination);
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

    report(Stage::Prepare);
    let partition = partition.into_writable()?;
    let mut backend = DeviceSnapshot::claim(
        &partition.file,
        tx,
        |view: &Path, snapshot: &Path| match route {
            Route::Ext4ToBtrfs => btrfs::stage_ext4_partition(view, snapshot),
            Route::Ext4ToNtfs => ntfs_engine::stage_partition(view, snapshot, start_sector),
            Route::BtrfsToExt4 => btrfs::stage_btrfs_to_ext4(view, snapshot),
            Route::BtrfsToNtfs => btrfs::stage_btrfs_to_ntfs(view, snapshot, start_sector),
            Route::NtfsToExt4 => ext4_engine::stage_partition(view, snapshot),
            Route::NtfsToBtrfs => btrfs::stage_ntfs_to_btrfs(view, snapshot),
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
    if source == Filesystem::Btrfs {
        backend.check_origin()?;
    }
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    partition_transaction::convert(&journal, &mut backend, tx)?;
    backend.close()
}

pub fn validate_consent(route: Route, allow_metadata_loss: bool) -> io::Result<()> {
    let message = match route {
        Route::NtfsToExt4 => "NTFS to ext4 replaces native Windows ownership and ACLs",
        Route::NtfsToBtrfs => {
            "NTFS to Btrfs replaces native Windows ownership, ACLs, creation and inode change times"
        }
        _ => return Ok(()),
    };
    if allow_metadata_loss {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{message}. Pass --allow-lossy-metadata to proceed"),
    ))
}

/// Recover an interrupted conversion when its mapper devices have been released.
pub fn recover(path: &Path) -> io::Result<RecoveryOutcome> {
    recover_identified(path, None)
}

pub fn recover_identified(path: &Path, expected_uuid: Option<&str>) -> io::Result<RecoveryOutcome> {
    let partition = Partition::open(path)?;
    partition.verify_uuid(expected_uuid)?;
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    let tx = match journal.inspect()? {
        Recovery::Staging(tx) | Recovery::ResumeMerge(tx) => tx,
        Recovery::Empty | Recovery::Complete(_) => return Ok(RecoveryOutcome::NothingPending),
    };
    Route::between(tx.source, tx.destination)?;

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
