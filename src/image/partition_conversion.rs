//! Connect native conversion engines to the partition transaction.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::adapters::Filesystem;
use crate::engine::{btrfs, ext4_to_ntfs as ntfs_engine};

use super::block::Partition;
use super::partition_journal::{Journal, Recovery, Transaction};
use super::partition_preflight::{check_btrfs_partition, check_ext4_partition};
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

fn convert_partition(path: &Path, source: Filesystem, destination: Filesystem) -> io::Result<()> {
    let partition = Partition::open(path)?;
    let inspect = |partition: &Partition| match source {
        Filesystem::Ext4 => check_ext4_partition(partition, destination),
        Filesystem::Btrfs => check_btrfs_partition(partition),
        Filesystem::Ntfs => unreachable!("no NTFS source route is connected"),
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
        |source: &Path, snapshot: &Path| match destination {
            Filesystem::Btrfs => btrfs::stage_ext4_partition(source, snapshot),
            Filesystem::Ntfs => ntfs_engine::stage_partition(source, snapshot, start_sector),
            Filesystem::Ext4 => btrfs::stage_btrfs_to_ext4(source, snapshot),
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
            | (Filesystem::Btrfs, Filesystem::Ext4)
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
    if tx.destination != Filesystem::Ntfs {
        return Ok(());
    }

    // The NTFS volume still ends before the recovery store. NTFS tools also
    // expect a boot-sector copy at the physical end of the partition.
    const SECTOR: u64 = 512;
    let volume = File::open(bounded)?;
    let mut primary = [0; SECTOR as usize];
    volume.read_exact_at(&mut primary, 0)?;
    let mut alternate = [0; SECTOR as usize];
    let volume_end = tx.layout.snapshot_range().start;
    volume.read_exact_at(&mut alternate, volume_end - SECTOR)?;
    if primary != alternate || &primary[3..11] != b"NTFS    " {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "staged NTFS boot records do not match",
        ));
    }
    // Merge intent remains durable until this idempotent write and the
    // raw-device check both finish. The trailer has its own aligned block.
    partition
        .file
        .write_all_at(&primary, partition.bytes - SECTOR)?;
    partition.file.sync_all()?;
    let raw = format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        partition.file.as_raw_fd()
    );
    Filesystem::Ntfs.check(Path::new(&raw))
}
